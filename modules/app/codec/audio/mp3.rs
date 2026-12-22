// MP3 codec kernel for unified decoder: Layer III of MPEG-1 (ISO 11172-3),
// MPEG-2 at the lower sampling frequencies (ISO 13818-3) and MPEG-2.5.
//
// Pipeline (mirrors minimp3.h, lieff/minimp3, CC0):
//   bitstream → frame buffer → side info → main_data → scalefactors
//   → huffman → requantize → MS / intensity stereo → reorder → antialias
//   → IMDCT (long/short) → change_sign → DCT-II → synthesis → PCM i16
//
// Where it leaves minimp3 it follows the standards: the LSF side
// information, scalefactors and band tables, intensity stereo (Section 8b),
// and windowing each block by its own block type (Section 11).
//
// The DSP layer is fixed point throughout: `i32` samples, `i64` products and
// accumulators, integer coefficient tables (formats in Section 5). It keeps
// minimp3's transforms and constants, so every target runs the same integer
// arithmetic, including cores the kernel gives no FPU.

use super::abi::contracts::audio_sample::format;
use super::abi::SyscallTable;
use super::{dev_log, fmt_i16_raw, fmt_u32_raw, POLL_IN, POLL_OUT};
use core::num::NonZeroU32;
use fluxor_rt::StepReturn;

// ============================================================================
// Section 1: Constants, BitReader
// ============================================================================

const IO_BUF_SIZE: usize = 256;
const SUBBANDS: usize = 32;
const GRANULE_SAMPLES: usize = 576;

/// MP3 decoder phases.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
enum Mp3Phase {
    Sync = 0,
    Frame = 1,
    Decode = 2,
}

// --- BitReader (pointer-based, no slices) ---
#[repr(C)]
struct BitReader {
    data: *const u8,
    data_len: usize,
    byte_pos: usize,
    bit_pos: u8,
}

fn br_new(data: *const u8, len: usize) -> BitReader {
    BitReader {
        data,
        data_len: len,
        byte_pos: 0,
        bit_pos: 0,
    }
}

fn br_bit_position(r: &BitReader) -> usize {
    r.byte_pos * 8 + r.bit_pos as usize
}

fn br_bits_remaining(r: &BitReader) -> usize {
    if r.byte_pos >= r.data_len {
        return 0;
    }
    (r.data_len - r.byte_pos) * 8 - r.bit_pos as usize
}

/// Read a single bit. Returns 0 or 1, or -1 on error.
fn br_read_bit(r: &mut BitReader) -> i32 {
    if r.byte_pos >= r.data_len {
        return -1;
    }
    let byte = unsafe { *r.data.add(r.byte_pos) };
    let bit = ((byte >> (7 - r.bit_pos)) & 1) as i32;
    r.bit_pos += 1;
    if r.bit_pos >= 8 {
        r.bit_pos = 0;
        r.byte_pos += 1;
    }
    bit
}

/// Read up to 25 bits. Returns value or -1 on error.
fn br_read_bits(r: &mut BitReader, count: u8) -> i32 {
    if count == 0 {
        return 0;
    }
    if br_bits_remaining(r) < count as usize {
        return -1;
    }
    let mut result: u32 = 0;
    let mut remaining = count;
    while remaining > 0 {
        let bits_in_current = 8 - r.bit_pos;
        let bits_to_read = if remaining < bits_in_current {
            remaining
        } else {
            bits_in_current
        };
        let shift = bits_in_current - bits_to_read;
        let mask = ((1u16 << bits_to_read) - 1) as u8;
        let byte = unsafe { *r.data.add(r.byte_pos) };
        let bits = (byte >> shift) & mask;
        result = (result << bits_to_read) | bits as u32;
        remaining -= bits_to_read;
        r.bit_pos += bits_to_read;
        if r.bit_pos >= 8 {
            r.bit_pos = 0;
            r.byte_pos += 1;
        }
    }
    result as i32
}

fn br_skip_bits(r: &mut BitReader, count: usize) -> i32 {
    if br_bits_remaining(r) < count {
        return -1;
    }
    let total_bits = r.bit_pos as usize + count;
    r.byte_pos += total_bits / 8;
    r.bit_pos = (total_bits - (total_bits / 8) * 8) as u8;
    0
}

// ============================================================================
// Section 2: Frame header parsing
// ============================================================================

// Layer III bitrates in kb/s by bitrate_index: MPEG-1 (ISO 11172-3
// §2.4.2.3), then the lower sampling frequencies of MPEG-2 (ISO 13818-3
// §2.4.2.3), which MPEG-2.5 shares. Index 0 (free format) and 15 are not
// decoded.
static BITRATE_TABLE: [u16; 16] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
];
static BITRATE_TABLE_LSF: [u16; 16] = [
    0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
];

// Sampling frequencies by sampling_frequency index, one row per version:
// MPEG-1 (ID 1), MPEG-2 (ID 0, ISO 13818-3), and MPEG-2.5 (the unofficial
// extension that reuses ID 0 behind a cleared twelfth sync bit). Every rate
// is distinct, so the rate alone selects the scalefactor band tables.
static SAMPLE_RATE_TABLE: [u32; 4] = [44100, 48000, 32000, 0];
static SAMPLE_RATE_TABLE_MPEG2: [u32; 4] = [22050, 24000, 16000, 0];
static SAMPLE_RATE_TABLE_MPEG25: [u32; 4] = [11025, 12000, 8000, 0];

const SLEN_TABLE: [(u8, u8); 16] = [
    (0, 0),
    (0, 1),
    (0, 2),
    (0, 3),
    (3, 0),
    (1, 1),
    (1, 2),
    (1, 3),
    (2, 1),
    (2, 2),
    (2, 3),
    (3, 1),
    (3, 2),
    (3, 3),
    (4, 2),
    (4, 3),
];

const PRETAB: [i32; 22] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 3, 2, 0,
];

// nr_of_sfb of ISO 13818-3 §2.4.3.2 (Table "number of scalefactor bands
// per partition"): how many scalefactors each of the four slen partitions
// carries. Rows: the scalefac_compress range (0..400, 400..500, 500..512,
// then the three ranges of the intensity-stereo right channel); columns:
// long blocks, short blocks, mixed blocks. Short counts are in windows
// (three per band); a mixed row's first entry is its six long bands.
static NR_OF_SFB: [[[u8; 4]; 3]; 6] = [
    [[6, 5, 5, 5], [9, 9, 9, 9], [6, 9, 9, 9]],
    [[6, 5, 7, 3], [9, 9, 12, 6], [6, 9, 12, 6]],
    [[11, 10, 0, 0], [18, 18, 0, 0], [15, 18, 0, 0]],
    [[7, 7, 7, 0], [12, 12, 12, 0], [6, 15, 12, 0]],
    [[6, 6, 6, 3], [12, 9, 9, 6], [6, 12, 9, 6]],
    [[8, 8, 5, 0], [15, 12, 9, 0], [6, 18, 9, 0]],
];

/// Parse header from 4 bytes at ptr. Returns 0, or a negative code when the
/// header is not a Layer III frame this decoder takes. Writes sample_rate,
/// channels, channel_mode, mode_extension, has_crc, the frame size, and
/// whether the frame is a lower-sampling-frequency one (MPEG-2 or MPEG-2.5:
/// one granule of 576 samples, the LSF side information and scalefactors).
fn parse_header(
    ptr: *const u8,
    out_sample_rate: &mut u32,
    out_channels: &mut u8,
    out_channel_mode: &mut u8,
    out_mode_ext: &mut u8,
    out_has_crc: &mut u8,
    out_frame_size: &mut usize,
    out_lsf: &mut u8,
) -> i32 {
    unsafe {
        let b0 = *ptr.add(0);
        let b1 = *ptr.add(1);
        let b2 = *ptr.add(2);
        let b3 = *ptr.add(3);

        if b0 != 0xFF || (b1 & 0xE0) != 0xE0 {
            return -1;
        }

        let version_bits = (b1 >> 3) & 0x03;
        let layer_bits = (b1 >> 1) & 0x03;
        let protection_bit = b1 & 0x01;

        // 3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5, 1 reserved.
        if version_bits == 1 {
            return -8;
        }
        let lsf = version_bits != 3;
        if layer_bits != 1 {
            return -8;
        }

        let bitrate_index = ((b2 >> 4) & 0x0F) as usize;
        let sample_rate_index = ((b2 >> 2) & 0x03) as usize;
        let padding = (b2 & 0x02) != 0;

        if bitrate_index >= 16 {
            return -2;
        }
        let bitrate_kbps = if lsf {
            *BITRATE_TABLE_LSF.as_ptr().add(bitrate_index)
        } else {
            *BITRATE_TABLE.as_ptr().add(bitrate_index)
        };
        if bitrate_kbps == 0 {
            return -2;
        }

        if sample_rate_index >= 4 {
            return -2;
        }
        let rates = match version_bits {
            3 => SAMPLE_RATE_TABLE.as_ptr(),
            2 => SAMPLE_RATE_TABLE_MPEG2.as_ptr(),
            _ => SAMPLE_RATE_TABLE_MPEG25.as_ptr(),
        };
        let sample_rate = *rates.add(sample_rate_index);
        let Some(rate_nz) = NonZeroU32::new(sample_rate) else {
            return -2;
        };

        let channel_mode_bits = (b3 >> 6) & 0x03;
        let mode_extension = (b3 >> 4) & 0x03;

        let channels = if channel_mode_bits == 3 { 1u8 } else { 2u8 };

        // Bytes per frame: samples per frame / 8 × bitrate / rate, the
        // samples being 1152 (MPEG-1) or 576 (LSF); at most 1441.
        let bytes_per_kbps: u32 = if lsf { 72 } else { 144 };
        let frame_size = (bytes_per_kbps * (bitrate_kbps as u32) * 1000 / rate_nz) as usize
            + if padding { 1 } else { 0 };

        *out_sample_rate = sample_rate;
        *out_channels = channels;
        *out_channel_mode = channel_mode_bits;
        *out_mode_ext = mode_extension;
        *out_has_crc = if protection_bit == 0 { 1 } else { 0 };
        *out_frame_size = frame_size;
        *out_lsf = lsf as u8;

        0
    }
}

// ============================================================================
// Section 3: Huffman tables (tree-based, CC0 public domain)
// ============================================================================

static LINBITS: [u8; 32] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 6, 8, 10, 13, 4, 5, 6, 7, 8, 9, 11,
    13,
];

// Packed Huffman tree (CC0 public domain, identical to minimp3's tabs[])
#[rustfmt::skip]
static TABS: [i16; 2164] = [
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    785,785,785,785,784,784,784,784,513,513,513,513,513,513,513,513,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,
    -255,1313,1298,1282,785,785,785,785,784,784,784,784,769,769,769,769,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,290,288,
    -255,1313,1298,1282,769,769,769,769,529,529,529,529,529,529,529,529,528,528,528,528,528,528,528,528,512,512,512,512,512,512,512,512,290,288,
    -253,-318,-351,-367,785,785,785,785,784,784,784,784,769,769,769,769,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,819,818,547,547,275,275,275,275,561,560,515,546,289,274,288,258,
    -254,-287,1329,1299,1314,1312,1057,1057,1042,1042,1026,1026,784,784,784,784,529,529,529,529,529,529,529,529,769,769,769,769,768,768,768,768,563,560,306,306,291,259,
    -252,-413,-477,-542,1298,-575,1041,1041,784,784,784,784,769,769,769,769,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,-383,-399,1107,1092,1106,1061,849,849,789,789,1104,1091,773,773,1076,1075,341,340,325,309,834,804,577,577,532,532,516,516,832,818,803,816,561,561,531,531,515,546,289,289,288,258,
    -252,-429,-493,-559,1057,1057,1042,1042,529,529,529,529,529,529,529,529,784,784,784,784,769,769,769,769,512,512,512,512,512,512,512,512,-382,1077,-415,1106,1061,1104,849,849,789,789,1091,1076,1029,1075,834,834,597,581,340,340,339,324,804,833,532,532,832,772,818,803,817,787,816,771,290,290,290,290,288,258,
    -253,-349,-414,-447,-463,1329,1299,-479,1314,1312,1057,1057,1042,1042,1026,1026,785,785,785,785,784,784,784,784,769,769,769,769,768,768,768,768,-319,851,821,-335,836,850,805,849,341,340,325,336,533,533,579,579,564,564,773,832,578,548,563,516,321,276,306,291,304,259,
    -251,-572,-733,-830,-863,-879,1041,1041,784,784,784,784,769,769,769,769,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,-511,-527,-543,1396,1351,1381,1366,1395,1335,1380,-559,1334,1138,1138,1063,1063,1350,1392,1031,1031,1062,1062,1364,1363,1120,1120,1333,1348,881,881,881,881,375,374,359,373,343,358,341,325,791,791,1123,1122,-703,1105,1045,-719,865,865,790,790,774,774,1104,1029,338,293,323,308,-799,-815,833,788,772,818,803,816,322,292,307,320,561,531,515,546,289,274,288,258,
    -251,-525,-605,-685,-765,-831,-846,1298,1057,1057,1312,1282,785,785,785,785,784,784,784,784,769,769,769,769,512,512,512,512,512,512,512,512,1399,1398,1383,1367,1382,1396,1351,-511,1381,1366,1139,1139,1079,1079,1124,1124,1364,1349,1363,1333,882,882,882,882,807,807,807,807,1094,1094,1136,1136,373,341,535,535,881,775,867,822,774,-591,324,338,-671,849,550,550,866,864,609,609,293,336,534,534,789,835,773,-751,834,804,308,307,833,788,832,772,562,562,547,547,305,275,560,515,290,290,
    -252,-397,-477,-557,-622,-653,-719,-735,-750,1329,1299,1314,1057,1057,1042,1042,1312,1282,1024,1024,785,785,785,785,784,784,784,784,769,769,769,769,-383,1127,1141,1111,1126,1140,1095,1110,869,869,883,883,1079,1109,882,882,375,374,807,868,838,881,791,-463,867,822,368,263,852,837,836,-543,610,610,550,550,352,336,534,534,865,774,851,821,850,805,593,533,579,564,773,832,578,578,548,548,577,577,307,276,306,291,516,560,259,259,
    -250,-2107,-2507,-2764,-2909,-2974,-3007,-3023,1041,1041,1040,1040,769,769,769,769,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,-767,-1052,-1213,-1277,-1358,-1405,-1469,-1535,-1550,-1582,-1614,-1647,-1662,-1694,-1726,-1759,-1774,-1807,-1822,-1854,-1886,1565,-1919,-1935,-1951,-1967,1731,1730,1580,1717,-1983,1729,1564,-1999,1548,-2015,-2031,1715,1595,-2047,1714,-2063,1610,-2079,1609,-2095,1323,1323,1457,1457,1307,1307,1712,1547,1641,1700,1699,1594,1685,1625,1442,1442,1322,1322,-780,-973,-910,1279,1278,1277,1262,1276,1261,1275,1215,1260,1229,-959,974,974,989,989,-943,735,478,478,495,463,506,414,-1039,1003,958,1017,927,942,987,957,431,476,1272,1167,1228,-1183,1256,-1199,895,895,941,941,1242,1227,1212,1135,1014,1014,490,489,503,487,910,1013,985,925,863,894,970,955,1012,847,-1343,831,755,755,984,909,428,366,754,559,-1391,752,486,457,924,997,698,698,983,893,740,740,908,877,739,739,667,667,953,938,497,287,271,271,683,606,590,712,726,574,302,302,738,736,481,286,526,725,605,711,636,724,696,651,589,681,666,710,364,467,573,695,466,466,301,465,379,379,709,604,665,679,316,316,634,633,436,436,464,269,424,394,452,332,438,363,347,408,393,448,331,422,362,407,392,421,346,406,391,376,375,359,1441,1306,-2367,1290,-2383,1337,-2399,-2415,1426,1321,-2431,1411,1336,-2447,-2463,-2479,1169,1169,1049,1049,1424,1289,1412,1352,1319,-2495,1154,1154,1064,1064,1153,1153,416,390,360,404,403,389,344,374,373,343,358,372,327,357,342,311,356,326,1395,1394,1137,1137,1047,1047,1365,1392,1287,1379,1334,1364,1349,1378,1318,1363,792,792,792,792,1152,1152,1032,1032,1121,1121,1046,1046,1120,1120,1030,1030,-2895,1106,1061,1104,849,849,789,789,1091,1076,1029,1090,1060,1075,833,833,309,324,532,532,832,772,818,803,561,561,531,560,515,546,289,274,288,258,
    -250,-1179,-1579,-1836,-1996,-2124,-2253,-2333,-2413,-2477,-2542,-2574,-2607,-2622,-2655,1314,1313,1298,1312,1282,785,785,785,785,1040,1040,1025,1025,768,768,768,768,-766,-798,-830,-862,-895,-911,-927,-943,-959,-975,-991,-1007,-1023,-1039,-1055,-1070,1724,1647,-1103,-1119,1631,1767,1662,1738,1708,1723,-1135,1780,1615,1779,1599,1677,1646,1778,1583,-1151,1777,1567,1737,1692,1765,1722,1707,1630,1751,1661,1764,1614,1736,1676,1763,1750,1645,1598,1721,1691,1762,1706,1582,1761,1566,-1167,1749,1629,767,766,751,765,494,494,735,764,719,749,734,763,447,447,748,718,477,506,431,491,446,476,461,505,415,430,475,445,504,399,460,489,414,503,383,474,429,459,502,502,746,752,488,398,501,473,413,472,486,271,480,270,-1439,-1455,1357,-1471,-1487,-1503,1341,1325,-1519,1489,1463,1403,1309,-1535,1372,1448,1418,1476,1356,1462,1387,-1551,1475,1340,1447,1402,1386,-1567,1068,1068,1474,1461,455,380,468,440,395,425,410,454,364,467,466,464,453,269,409,448,268,432,1371,1473,1432,1417,1308,1460,1355,1446,1459,1431,1083,1083,1401,1416,1458,1445,1067,1067,1370,1457,1051,1051,1291,1430,1385,1444,1354,1415,1400,1443,1082,1082,1173,1113,1186,1066,1185,1050,-1967,1158,1128,1172,1097,1171,1081,-1983,1157,1112,416,266,375,400,1170,1142,1127,1065,793,793,1169,1033,1156,1096,1141,1111,1155,1080,1126,1140,898,898,808,808,897,897,792,792,1095,1152,1032,1125,1110,1139,1079,1124,882,807,838,881,853,791,-2319,867,368,263,822,852,837,866,806,865,-2399,851,352,262,534,534,821,836,594,594,549,549,593,593,533,533,848,773,579,579,564,578,548,563,276,276,577,576,306,291,516,560,305,305,275,259,
    -251,-892,-2058,-2620,-2828,-2957,-3023,-3039,1041,1041,1040,1040,769,769,769,769,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,256,-511,-527,-543,-559,1530,-575,-591,1528,1527,1407,1526,1391,1023,1023,1023,1023,1525,1375,1268,1268,1103,1103,1087,1087,1039,1039,1523,-604,815,815,815,815,510,495,509,479,508,463,507,447,431,505,415,399,-734,-782,1262,-815,1259,1244,-831,1258,1228,-847,-863,1196,-879,1253,987,987,748,-767,493,493,462,477,414,414,686,669,478,446,461,445,474,429,487,458,412,471,1266,1264,1009,1009,799,799,-1019,-1276,-1452,-1581,-1677,-1757,-1821,-1886,-1933,-1997,1257,1257,1483,1468,1512,1422,1497,1406,1467,1496,1421,1510,1134,1134,1225,1225,1466,1451,1374,1405,1252,1252,1358,1480,1164,1164,1251,1251,1238,1238,1389,1465,-1407,1054,1101,-1423,1207,-1439,830,830,1248,1038,1237,1117,1223,1148,1236,1208,411,426,395,410,379,269,1193,1222,1132,1235,1221,1116,976,976,1192,1162,1177,1220,1131,1191,963,963,-1647,961,780,-1663,558,558,994,993,437,408,393,407,829,978,813,797,947,-1743,721,721,377,392,844,950,828,890,706,706,812,859,796,960,948,843,934,874,571,571,-1919,690,555,689,421,346,539,539,944,779,918,873,932,842,903,888,570,570,931,917,674,674,-2575,1562,-2591,1609,-2607,1654,1322,1322,1441,1441,1696,1546,1683,1593,1669,1624,1426,1426,1321,1321,1639,1680,1425,1425,1305,1305,1545,1668,1608,1623,1667,1592,1638,1666,1320,1320,1652,1607,1409,1409,1304,1304,1288,1288,1664,1637,1395,1395,1335,1335,1622,1636,1394,1394,1319,1319,1606,1621,1392,1392,1137,1137,1137,1137,345,390,360,375,404,373,1047,-2751,-2767,-2783,1062,1121,1046,-2799,1077,-2815,1106,1061,789,789,1105,1104,263,355,310,340,325,354,352,262,339,324,1091,1076,1029,1090,1060,1075,833,833,788,788,1088,1028,818,818,803,803,561,561,531,531,816,771,546,546,289,274,288,258,
    -253,-317,-381,-446,-478,-509,1279,1279,-811,-1179,-1451,-1756,-1900,-2028,-2189,-2253,-2333,-2414,-2445,-2511,-2526,1313,1298,-2559,1041,1041,1040,1040,1025,1025,1024,1024,1022,1007,1021,991,1020,975,1019,959,687,687,1018,1017,671,671,655,655,1016,1015,639,639,758,758,623,623,757,607,756,591,755,575,754,559,543,543,1009,783,-575,-621,-685,-749,496,-590,750,749,734,748,974,989,1003,958,988,973,1002,942,987,957,972,1001,926,986,941,971,956,1000,910,985,925,999,894,970,-1071,-1087,-1102,1390,-1135,1436,1509,1451,1374,-1151,1405,1358,1480,1420,-1167,1507,1494,1389,1342,1465,1435,1450,1326,1505,1310,1493,1373,1479,1404,1492,1464,1419,428,443,472,397,736,526,464,464,486,457,442,471,484,482,1357,1449,1434,1478,1388,1491,1341,1490,1325,1489,1463,1403,1309,1477,1372,1448,1418,1433,1476,1356,1462,1387,-1439,1475,1340,1447,1402,1474,1324,1461,1371,1473,269,448,1432,1417,1308,1460,-1711,1459,-1727,1441,1099,1099,1446,1386,1431,1401,-1743,1289,1083,1083,1160,1160,1458,1445,1067,1067,1370,1457,1307,1430,1129,1129,1098,1098,268,432,267,416,266,400,-1887,1144,1187,1082,1173,1113,1186,1066,1050,1158,1128,1143,1172,1097,1171,1081,420,391,1157,1112,1170,1142,1127,1065,1169,1049,1156,1096,1141,1111,1155,1080,1126,1154,1064,1153,1140,1095,1048,-2159,1125,1110,1137,-2175,823,823,1139,1138,807,807,384,264,368,263,868,838,853,791,867,822,852,837,866,806,865,790,-2319,851,821,836,352,262,850,805,849,-2399,533,533,835,820,336,261,578,548,563,577,532,532,832,772,562,562,547,547,305,275,560,515,290,290,288,258,
];

// Table number to offset mapping into TABS
static TABINDEX: [i16; 32] = [
    0, 32, 64, 98, 0, 132, 180, 218, 292, 364, 426, 538, 648, 746, 0, 1126, 1460, 1460, 1460, 1460,
    1460, 1460, 1460, 1460, 1842, 1842, 1842, 1842, 1842, 1842, 1842, 1842,
];

// Count1 table A (table 32)
static TAB32: [u8; 28] = [
    130, 162, 193, 209, 44, 28, 76, 140, 9, 9, 9, 9, 9, 9, 9, 9, 190, 254, 222, 238, 126, 94, 157,
    157, 109, 61, 173, 205,
];

// Count1 table B (table 33)
static TAB33: [u8; 16] = [
    252, 236, 220, 204, 188, 172, 156, 140, 124, 108, 92, 76, 60, 44, 28, 12,
];

// ============================================================================
// Section 3b: Cached bitstream reader + tree-based Huffman decode
// ============================================================================

#[repr(C)]
struct BsCached {
    cache: u32,
    sh: i32,
    next: *const u8,
    limit: *const u8,
    /// Bytes taken into the cache, counting the zero bytes that stand in
    /// for those past `limit`, so that the bit position stays exact when a
    /// granule's data ends at the end of the buffer.
    loaded: usize,
}

fn bs_cached_new(data: *const u8, byte_offset: usize, data_len: usize) -> BsCached {
    unsafe {
        let start = data.add(byte_offset);
        let limit = data.add(data_len);
        let mut cache: u32 = 0;
        let avail = if data_len > byte_offset {
            data_len - byte_offset
        } else {
            0
        };
        let init_bytes = if avail > 4 { 4 } else { avail };
        let mut i: usize = 0;
        while i < init_bytes {
            cache |= (*start.add(i) as u32) << (24 - (i << 3));
            i += 1;
        }
        let next = start.add(init_bytes);
        let sh = 24 - (init_bytes as i32) * 8;
        BsCached {
            cache,
            sh,
            next,
            limit,
            loaded: init_bytes,
        }
    }
}

impl BsCached {
    #[inline(always)]
    fn peek(&self, n: u32) -> u32 {
        self.cache >> (32 - n)
    }

    #[inline(always)]
    fn flush(&mut self, n: u32) {
        self.cache <<= n;
        self.sh += n as i32;
    }

    /// Bits read since the first byte the reader was given.
    #[inline(always)]
    fn bit_pos(&self) -> usize {
        (self.loaded as isize * 8 + self.sh as isize - 24) as usize
    }

    #[inline(always)]
    fn check(&mut self) {
        unsafe {
            while self.sh >= 0 {
                if self.next < self.limit {
                    self.cache |= (*self.next as u32) << self.sh as u32;
                    self.next = self.next.add(1);
                }
                self.loaded += 1;
                self.sh -= 8;
            }
        }
    }
}

/// Decode one (x, y) pair from the Huffman tree.
fn decode_pair_tree(bs: &mut BsCached, tab_num: u8, linbits: u8) -> (i32, i32) {
    unsafe {
        let codebook = TABS
            .as_ptr()
            .add(*TABINDEX.as_ptr().add(tab_num as usize) as usize);
        let mut w: u32 = 5;
        let mut leaf = *codebook.add(bs.peek(w) as usize) as i32;
        while leaf < 0 {
            bs.flush(w);
            w = (leaf & 7) as u32;
            let idx = bs.peek(w) as i32 - (leaf >> 3);
            leaf = *codebook.add(idx as usize) as i32;
        }
        bs.flush((leaf >> 8) as u32);

        let mut vals = [leaf & 0x0F, (leaf >> 4) & 0x0F];
        let mut j: usize = 0;
        while j < 2 {
            let mut lsb = *vals.as_ptr().add(j);
            if lsb != 0 {
                if linbits > 0 && lsb == 15 {
                    lsb += bs.peek(linbits as u32) as i32;
                    bs.flush(linbits as u32);
                    bs.check();
                }
                if (bs.cache >> 31) != 0 {
                    lsb = -lsb;
                }
                bs.flush(1);
            }
            *vals.as_mut_ptr().add(j) = lsb;
            j += 1;
        }

        bs.check();
        (*vals.as_ptr().add(0), *vals.as_ptr().add(1))
    }
}

/// Read one count1 codeword from table A or B and return its leaf: bits
/// 7..4 say which of (v, w, x, y) are non-zero and carry a sign bit.
fn decode_quad_leaf(bs: &mut BsCached, use_table_b: bool) -> i32 {
    unsafe {
        let codebook: *const u8 = if use_table_b {
            TAB33.as_ptr()
        } else {
            TAB32.as_ptr()
        };
        let mut leaf = *codebook.add(bs.peek(4) as usize) as i32;
        if (leaf & 8) == 0 {
            let extra_bits = (leaf & 3) as u32;
            let base = (leaf >> 3) as u32;
            let idx = base + (bs.cache << 4 >> (32 - extra_bits));
            leaf = *codebook.add(idx as usize) as i32;
        }
        bs.flush((leaf & 7) as u32);
        leaf
    }
}

/// The values of a count1 quad whose leaf has been read: a sign bit per
/// non-zero value.
fn decode_quad_signs(bs: &mut BsCached, leaf: i32) -> (i32, i32, i32, i32) {
    {
        let mut v: i32 = 0;
        let mut w: i32 = 0;
        let mut x: i32 = 0;
        let mut y: i32 = 0;

        if (leaf & 128) != 0 {
            v = if (bs.cache >> 31) != 0 { -1 } else { 1 };
            bs.flush(1);
        }
        if (leaf & 64) != 0 {
            w = if (bs.cache >> 31) != 0 { -1 } else { 1 };
            bs.flush(1);
        }
        if (leaf & 32) != 0 {
            x = if (bs.cache >> 31) != 0 { -1 } else { 1 };
            bs.flush(1);
        }
        if (leaf & 16) != 0 {
            y = if (bs.cache >> 31) != 0 { -1 } else { 1 };
            bs.flush(1);
        }

        bs.check();
        (v, w, x, y)
    }
}

// ============================================================================
// Section 4: Spectral data decoding (tree-based Huffman)
// ============================================================================

/// The line where a big_values region ends: after `n_sfb_windows` long
/// bands for a long block; for short and mixed blocks region0 is 36 lines
/// (72 at 8 kHz) and region1 the rest, as ffmpeg and ISO 11172-3 place them
/// (an LSF mixed block's region0 also ends at line 36, not at long band 8).
fn region_boundary_lines(n_sfb_windows: usize, block_type: u8, sample_rate: u32) -> usize {
    unsafe {
        if block_type != 2 {
            let t = get_sfb_table(sample_rate);
            let i = n_sfb_windows.min(22);
            return *t.add(i);
        }
        // Short and mixed blocks: region0 is the first three short bands of
        // all three windows (36 lines; 72 at 8 kHz, whose short bands are
        // twice as wide), and region1 runs to the end (region2 is empty).
        // For a mixed block that is the long part at every rate.
        if n_sfb_windows <= 9 {
            9 * *get_sfb_short_widths(sample_rate) as usize
        } else {
            GRANULE_SAMPLES
        }
    }
}

/// Decode all spectral data for one granule/channel using tree-based Huffman.
/// Output is raw signed integer quanta (sign(is) * |is|). pow_4_3 and gain are
/// applied later in requantize().
fn decode_spectral_data(
    reader: &mut BitReader,
    big_values: u16,
    table_select: *const u8,
    region0_count: u8,
    region1_count: u8,
    count1table_select: bool,
    part2_3_length: u16,
    output: *mut i32,
    block_type: u8,
    sample_rate: u32,
) -> i32 {
    unsafe {
        let mut i: usize = 0;
        while i < 576 {
            *output.add(i) = 0;
            i += 1;
        }

        // Region boundaries: minimp3 walks `region_count[i] + 1` SFB-windows
        // per region. The line boundary depends on the block type's sfbtab.
        // big_values counts pairs; more than 288 would run past the granule.
        let big_values = big_values.min(288);
        let region0_end_raw =
            region_boundary_lines(region0_count as usize + 1, block_type, sample_rate);
        let region1_end_raw = region_boundary_lines(
            region0_count as usize + region1_count as usize + 2,
            block_type,
            sample_rate,
        );
        let region0_end = if region0_end_raw < big_values as usize * 2 {
            region0_end_raw
        } else {
            big_values as usize * 2
        };
        let region1_end = if region1_end_raw < big_values as usize * 2 {
            region1_end_raw
        } else {
            big_values as usize * 2
        };
        let big_values_end = big_values as usize * 2;

        let start_bit = br_bit_position(reader);
        let part2_3_end = start_bit + part2_3_length as usize;

        let byte_off = reader.byte_pos;
        let bit_off = reader.bit_pos as u32;
        let mut bs = bs_cached_new(reader.data, byte_off, reader.data_len);
        if bit_off > 0 {
            bs.flush(bit_off);
        }
        bs.check();

        let regions: [(usize, usize, u8); 3] = [
            (0, region0_end, *table_select.add(0)),
            (region0_end, region1_end, *table_select.add(1)),
            (region1_end, big_values_end, *table_select.add(2)),
        ];

        let mut ri: usize = 0;
        while ri < 3 {
            let (rstart, rend, tab) = *regions.as_ptr().add(ri);
            if rend > rstart && tab != 0 && tab != 4 && tab != 14 {
                let linbits = *LINBITS.as_ptr().add(tab as usize);
                let mut pos = rstart;
                while pos + 1 < rend {
                    let (x, y) = decode_pair_tree(&mut bs, tab, linbits);
                    *output.add(pos) = x;
                    *output.add(pos + 1) = y;
                    pos += 2;
                }
            }
            ri += 1;
        }

        // count1 region: quads until the granule's bits run out. A quad that
        // ends past `part2_3_length`, its sign bits included, is not part of
        // this granule and is dropped (ISO 11172-3 §2.4.2.7: part2_3_length
        // bounds the granule's Huffman data).
        let base_bit = byte_off * 8;
        let mut pos = big_values_end;
        while pos + 3 < 576 {
            if base_bit + bs.bit_pos() >= part2_3_end {
                break;
            }
            let leaf = decode_quad_leaf(&mut bs, count1table_select);
            let (v, w, x, y) = decode_quad_signs(&mut bs, leaf);
            if base_bit + bs.bit_pos() > part2_3_end {
                break;
            }
            *output.add(pos) = v;
            *output.add(pos + 1) = w;
            *output.add(pos + 2) = x;
            *output.add(pos + 3) = y;
            pos += 4;
        }

        let consumed_total = part2_3_length as usize;
        reader.byte_pos = (start_bit + consumed_total) >> 3;
        reader.bit_pos = ((start_bit + consumed_total) & 7) as u8;

        0
    }
}

// ============================================================================
// Section 5: Fixed-point formats, requantize tables (mirrors minimp3
// L3_pow_43 / g_pow43 / L3_ldexp_q2)
// ============================================================================

// Sample format. Every spectral line, subband sample and synthesis history
// value is an `i32` holding the decoder's working amplitude × 2^FRAC_BITS.
// The working amplitude is minimp3's: half the ISO 11172-3 amplitude (the
// dequantiser gain carries the 1/2), so a full-scale tone peaks near 0.55 and
// the synthesis window, which is the ISO window × 2^16, lands directly in
// PCM units. One output LSB is therefore 2^FRAC_BITS in the synthesis
// accumulator, and rounding a sample to 2^-FRAC_BITS moves the output by at
// most about a hundredth of an LSB. At 23 bits the worst sample differs from
// ffmpeg's float decoder by 1 LSB; two fewer bits make it 2, and more buy
// nothing and cost headroom.
const FRAC_BITS: u32 = 23;

// Bounds that keep every stage inside `i32` whatever the bitstream says.
//
// LINE_MAX caps a requantised line. MS stereo (×2; an intensity band's gain
// is at most √2), the antialias butterflies (×√2) and the IMDCT's transform
// grow a line by at most 2 × √2 × 16.2 < 46× — 16.2 is the 36-point
// transform's worst case over every intermediate and windowed output, short
// blocks 5.4 — so 46 × 2^25 < 2^31. An IMDCT output adds the previous
// block's windowed tail and is saturated at SUBBAND_MAX, so no block
// sequence can overflow it. 2^25 is 4.0 in the working amplitude, about 7×
// the loudest line a full-scale stream produces.
const LINE_MAX: i32 = 1 << 25;
// SUBBAND_MAX caps a subband sample entering the polyphase DCT-II, whose
// intermediates reach at most 76× its largest input (exactly 75.99; 32× at
// the outputs), so 76 × 2^24 < 2^31. 2^24 is 2.0 in the working amplitude: a subband sample
// that large already drives the output several times past full scale.
const SUBBAND_MAX: i32 = 1 << 24;

/// `x × c` for a coefficient `c` in Q30, rounded to nearest.
#[inline(always)]
fn mul_q30(x: i32, c: i32) -> i32 {
    ((x as i64 * c as i64 + (1 << 29)) >> 30) as i32
}

/// `x × c` for a coefficient `c` in Q29, rounded to nearest.
#[inline(always)]
fn mul_q29(x: i32, c: i32) -> i32 {
    ((x as i64 * c as i64 + (1 << 28)) >> 29) as i32
}

/// `x × c` for a coefficient `c` in Q27, rounded to nearest.
#[inline(always)]
fn mul_q27(x: i32, c: i32) -> i32 {
    ((x as i64 * c as i64 + (1 << 26)) >> 27) as i32
}

/// A sum of products of samples and Q30 coefficients, back to a sample,
/// rounded to nearest.
#[inline(always)]
fn round_q30(acc: i64) -> i32 {
    ((acc + (1 << 29)) >> 30) as i32
}

/// `x / 2`, rounded to nearest.
#[inline(always)]
fn half(x: i32) -> i32 {
    (x + 1) >> 1
}

// g_pow43 from minimp3.h, non-negative half: `G_POW43[x]` = round(x^(4/3) ×
// 2^22) for x in 0..=128. 128^(4/3) × 2^22 still fits a `u32`.
static G_POW43: [u32; 129] = [
    0, 4194304, 10568984, 18147699, 26632170, 35860795, 45729337, 56163904, 67108864, 78520535,
    90363540, 102608534, 115230709, 128208762, 141524171, 155160648, 169103741, 183340523,
    197859350, 212649666, 227701853, 243007101, 258557305, 274344981, 290363191, 306605482,
    323065837, 339738624, 356618564, 373700692, 390980332, 408453069, 426114725, 443961344,
    461989169, 480194628, 498574320, 517125003, 535843582, 554727097, 573772716, 592977726,
    612339523, 631855609, 651523582, 671341132, 691306033, 711416142, 731669392, 752063788,
    772597403, 793268373, 814074897, 835015231, 856087688, 877290629, 898622470, 920081670,
    941666736, 963376216, 985208700, 1007162819, 1029237238, 1051430660, 1073741824, 1096169499,
    1118712486, 1141369619, 1164139758, 1187021793, 1210014639, 1233117240, 1256328562, 1279647595,
    1303073354, 1326604876, 1350241217, 1373981457, 1397824693, 1421770044, 1445816646, 1469963653,
    1494210238, 1518555589, 1542998910, 1567539424, 1592176366, 1616908986, 1641736552, 1666658341,
    1691673647, 1716781775, 1741982045, 1767273788, 1792656346, 1818129074, 1843691338, 1869342516,
    1895081995, 1920909174, 1946823461, 1972824274, 1998911042, 2025083200, 2051340197, 2077681487,
    2104106534, 2130614810, 2157205797, 2183878982, 2210633862, 2237469942, 2264386732, 2291383752,
    2318460528, 2345616592, 2372851485, 2400164752, 2427555947, 2455024628, 2482570360, 2510192716,
    2537891272, 2565665611, 2593515323, 2621440000, 2649439243, 2677512657, 2705659852,
];

// Coefficients of minimp3's second-order expansion (1 + f)^(4/3) ≈
// 1 + f × (4/3 + f × 2/9), in Q30: round(4/3 × 2^30), round(2/9 × 2^30).
const POW43_C1: i64 = 1431655765;
const POW43_C2: i64 = 238609294;

/// L3_pow_43 from minimp3.h. Returns x^(4/3) for 0 <= x <= 8206 as
/// `(mantissa, shift)`, the value being `mantissa × 2^shift` with the
/// mantissa in Q22. Below 129 it is the table; above, the table entry for the
/// nearest multiple of 64 refined by the expansion.
#[inline]
fn l3_pow_43(x: i32) -> (u32, u32) {
    if x < 129 {
        return (unsafe { *G_POW43.as_ptr().add(x as usize) }, 0);
    }
    let mut shift: u32 = 8;
    let mut xv = x;
    if xv < 1024 {
        shift = 4;
        xv <<= 3;
    }
    // sign tracks the rounding direction for the lookup index
    let sign = 2i32.wrapping_mul(xv) & 64;
    let num = (xv & 63) - sign;
    let den = (xv & !63) + sign;
    // frac = num / den, |frac| <= 1/32, in Q25 (num << 25 stays below 2^30),
    // truncated toward zero; den is at least 128 (x > 128).
    let Some(den) = NonZeroU32::new(den as u32) else {
        return (0, 0);
    };
    let mag = ((num.unsigned_abs() << 25) / den) as i64;
    let frac = if num < 0 { -mag } else { mag };
    let inner = POW43_C1 + ((frac * POW43_C2) >> 25);
    let poly = (1i64 << 30) + ((frac * inner) >> 25);
    let lookup = unsafe { *G_POW43.as_ptr().add(((xv + sign) >> 6) as usize) };
    (
        ((lookup as u64 * poly as u64 + (1 << 29)) >> 30) as u32,
        shift,
    )
}

// L3_ldexp_q2's fractional quarter-steps: `G_EXPFRAC[r]` = round(2^(-r/4) ×
// 2^31), held as `u32` so that r = 0 (exactly 2^31) fits.
static G_EXPFRAC: [u32; 4] = [2147483648, 1805811301, 1518500250, 1276901417];

/// L3_ldexp_q2 applied to one line's magnitude: `pow43 × 2^(-exp_q2 / 4)` in
/// the sample format, rounded to nearest and saturated at `LINE_MAX`.
/// `exp_q2` already includes the granule gain, so it may be negative (a gain
/// above unity); the global gain bounds it below by -41.
#[inline]
fn l3_ldexp_q2(pow43: (u32, u32), exp_q2: i32) -> i32 {
    let (m, m_shift) = pow43;
    let frac = unsafe { *G_EXPFRAC.as_ptr().add((exp_q2 & 3) as usize) };
    // m (Q22) × frac (Q31) is Q53. Whole quarter-steps fold into the shift,
    // which stays >= 53 - 23 - 8 - 11 = 11 for every legal exp_q2.
    let sh = 53 - FRAC_BITS as i32 - m_shift as i32 + (exp_q2 >> 2);
    if sh >= 64 {
        return 0;
    }
    let v = (m as u64 * frac as u64 + (1u64 << (sh - 1))) >> sh;
    if v > LINE_MAX as u64 {
        LINE_MAX
    } else {
        v as i32
    }
}

/// One requantised line: sign(q) × |q|^(4/3) × 2^(-exp_q2 / 4).
#[inline]
fn l3_requant_line(q: i32, exp_q2: i32) -> i32 {
    if q == 0 {
        0
    } else if q > 0 {
        l3_ldexp_q2(l3_pow_43(q), exp_q2)
    } else {
        -l3_ldexp_q2(l3_pow_43(-q), exp_q2)
    }
}

// ============================================================================
// Section 6: Scalefactor band tables
// ============================================================================

/// Long-block scalefactor band boundaries (line offsets). 23 entries; 0 and 576
/// are sentinels.
static SFB_LONG_44100: [usize; 23] = [
    0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 52, 62, 74, 90, 110, 134, 162, 196, 238, 288, 342, 418,
    576,
];
static SFB_LONG_48000: [usize; 23] = [
    0, 4, 8, 12, 16, 20, 24, 30, 36, 42, 50, 60, 72, 88, 106, 128, 156, 190, 230, 276, 330, 384,
    576,
];
static SFB_LONG_32000: [usize; 23] = [
    0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 54, 66, 82, 102, 126, 156, 194, 240, 296, 364, 448, 550,
    576,
];

// The lower sampling frequencies (ISO 13818-3 Table B.2; 11.025 and 12 kHz,
// MPEG-2.5, share the 16 kHz bands, and 8 kHz doubles them).
static SFB_LONG_22050: [usize; 23] = [
    0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 116, 140, 168, 200, 238, 284, 336, 396, 464, 522,
    576,
];
static SFB_LONG_24000: [usize; 23] = [
    0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 114, 136, 162, 194, 232, 278, 332, 394, 464, 540,
    576,
];
static SFB_LONG_16000: [usize; 23] = [
    0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 116, 140, 168, 200, 238, 284, 336, 396, 464, 522,
    576,
];
static SFB_LONG_8000: [usize; 23] = [
    0, 12, 24, 36, 48, 60, 72, 88, 108, 132, 160, 192, 232, 280, 336, 400, 476, 566, 568, 570, 572,
    574, 576,
];

fn get_sfb_table(sample_rate: u32) -> *const usize {
    match sample_rate {
        48000 => SFB_LONG_48000.as_ptr(),
        32000 => SFB_LONG_32000.as_ptr(),
        22050 => SFB_LONG_22050.as_ptr(),
        24000 => SFB_LONG_24000.as_ptr(),
        16000 | 11025 | 12000 => SFB_LONG_16000.as_ptr(),
        8000 => SFB_LONG_8000.as_ptr(),
        _ => SFB_LONG_44100.as_ptr(),
    }
}

// Short-block scalefactor band widths (13 entries, zero-terminated). Each entry
// is the width of ONE window (multiplied by 3 windows total).
static SFB_SHORT_W_48000: [u8; 14] = [4, 4, 4, 4, 6, 6, 10, 12, 14, 16, 20, 26, 66, 0];
static SFB_SHORT_W_44100: [u8; 14] = [4, 4, 4, 4, 6, 8, 10, 12, 14, 18, 22, 30, 56, 0];
static SFB_SHORT_W_32000: [u8; 14] = [4, 4, 4, 4, 6, 8, 12, 16, 20, 26, 34, 42, 12, 0];

static SFB_SHORT_W_22050: [u8; 14] = [4, 4, 4, 6, 6, 8, 10, 14, 18, 26, 32, 42, 18, 0];
static SFB_SHORT_W_24000: [u8; 14] = [4, 4, 4, 6, 8, 10, 12, 14, 18, 24, 32, 44, 12, 0];
static SFB_SHORT_W_16000: [u8; 14] = [4, 4, 4, 6, 8, 10, 12, 14, 18, 24, 30, 40, 18, 0];
static SFB_SHORT_W_8000: [u8; 14] = [8, 8, 8, 12, 16, 20, 24, 28, 36, 2, 2, 2, 26, 0];

fn get_sfb_short_widths(sample_rate: u32) -> *const u8 {
    match sample_rate {
        48000 => SFB_SHORT_W_48000.as_ptr(),
        32000 => SFB_SHORT_W_32000.as_ptr(),
        22050 => SFB_SHORT_W_22050.as_ptr(),
        24000 => SFB_SHORT_W_24000.as_ptr(),
        16000 | 11025 | 12000 => SFB_SHORT_W_16000.as_ptr(),
        8000 => SFB_SHORT_W_8000.as_ptr(),
        _ => SFB_SHORT_W_44100.as_ptr(),
    }
}

/// The long scalefactor bands a mixed block keeps before its short bands
/// (which start at short band 3): 8 for MPEG-1, 6 for LSF (ISO 13818-3
/// §2.4.3.2). Both end at line 36, or 72 at 8 kHz.
fn mixed_long_sfbs(lsf: bool) -> usize {
    if lsf {
        6
    } else {
        8
    }
}

// ============================================================================
// Section 7: Requantize (per-band gain * pow_4_3, in the sample format)
//
// Mirrors minimp3 L3_decode_scalefactors gain-exp arithmetic, applied to our
// existing scalefactor decode (`Mp3State::scalefactors`). The output `freq` is
// signed fixed point; sign comes from the integer quanta sign.
// ============================================================================

/// Apply requantization to the 576 spectral samples of one granule/channel.
///
/// - `is`: signed integer quanta from huffman (size 576)
/// - `freq`: output spectral samples in the sample format (size 576)
/// - `scf`: 39 scalefactor bytes for this granule/channel (already includes the
///   raw `iscf` values from the bitstream; preflag/pretab and subblock_gain are
///   added here)
/// - `global_gain`, `scalefac_scale`, `preflag`: from side info
/// - `block_type` ∈ {0,1,3} long-like, 2 short (pure or mixed)
/// - `mixed`: mixed_block_flag (only meaningful when block_type==2)
/// - `subblock_gain[3]`: short-block per-window gain (block_type==2)
/// - `sample_rate`, `ms_stereo`: needed for gain adjustment
/// - `lsf`: an MPEG-2/2.5 granule (its mixed blocks keep 6 long bands)
fn requantize(
    is: *const i32,
    freq: *mut i32,
    scf: *const u8,
    global_gain: u8,
    scalefac_scale: bool,
    block_type: u8,
    mixed: bool,
    subblock_gain: *const u8,
    preflag: bool,
    sample_rate: u32,
    ms_stereo: bool,
    lsf: bool,
) {
    unsafe {
        // gain_exp = global_gain + BITS_DEQUANTIZER_OUT*4 - 210 - (MS?2:0)
        //          = global_gain - 4 - 210 - (MS?2:0)
        // BITS_DEQUANTIZER_OUT = -1 in minimp3 → factor of 1/2 in output domain.
        // A line is pow43(|is|) × 2^(gain_exp / 4) × 2^(-band_exp_q2 / 4), so
        // each band hands l3_ldexp_q2 the single exponent band_exp_q2 - gain_exp.
        let ms_adj: i32 = if ms_stereo { 2 } else { 0 };
        let gain_exp = global_gain as i32 - 4 - 210 - ms_adj;

        let scf_shift = if scalefac_scale { 2u32 } else { 1u32 };

        if block_type == 2 && !mixed {
            // PURE SHORT BLOCK
            // 13 short SFBs × 3 windows. SFB index → scf slot = sfb*3 + win.
            // Widths: SFB_SHORT_W_RATE[sfb] for each window.
            let widths = get_sfb_short_widths(sample_rate);
            let mut pos: usize = 0;
            let mut sfb: usize = 0;
            while sfb < 13 {
                let w = *widths.add(sfb) as usize;
                if w == 0 {
                    break;
                }
                let mut win: usize = 0;
                while win < 3 {
                    let scf_slot = sfb * 3 + win;
                    let sf_val: i32 = if scf_slot < 39 {
                        *scf.add(scf_slot) as i32
                    } else {
                        0
                    };
                    // subblock_gain folded via *8 in the exponent.
                    let sbg = *subblock_gain.add(win) as i32 * 8;
                    let exp_q2 = ((sf_val as i32) << scf_shift) + sbg - gain_exp;
                    let mut k: usize = 0;
                    while k < w {
                        *freq.add(pos + k) = l3_requant_line(*is.add(pos + k), exp_q2);
                        k += 1;
                    }
                    pos += w;
                    win += 1;
                }
                sfb += 1;
            }
            while pos < GRANULE_SAMPLES {
                *freq.add(pos) = 0;
                pos += 1;
            }
        } else if block_type == 2 && mixed {
            // MIXED BLOCK — the long bands up to line 36 (72 at 8 kHz),
            // `mixed_long_sfbs` of them, then the short bands from short
            // band 3 on. Scalefactor slots follow the order they are read
            // in: the long bands, then three per short band.
            let long_table = get_sfb_table(sample_rate);
            let long_sfb_count = mixed_long_sfbs(lsf);

            // Pass A: long bands 0..long_sfb_count-1
            let mut pos: usize = 0;
            let mut sfb: usize = 0;
            while sfb < long_sfb_count {
                let a = *long_table.add(sfb);
                let b = *long_table.add(sfb + 1);
                let w = b - a;
                let sf_val: i32 = *scf.add(sfb) as i32;
                // pretab is zero over every mixed block's long bands.
                let exp_q2 = ((sf_val as i32) << scf_shift) - gain_exp;
                let mut k: usize = 0;
                while k < w {
                    *freq.add(pos + k) = l3_requant_line(*is.add(pos + k), exp_q2);
                    k += 1;
                }
                pos += w;
                sfb += 1;
            }

            // Pass B: short bands 3..12 from the same line position.
            let widths = get_sfb_short_widths(sample_rate);
            let first_short: usize = 3;
            let mut sfb_short: usize = first_short;
            let mut scf_base: usize = long_sfb_count;
            while sfb_short < 13 {
                let w = *widths.add(sfb_short) as usize;
                if w == 0 {
                    break;
                }
                let mut win: usize = 0;
                while win < 3 {
                    let scf_slot = scf_base + win;
                    let sf_val: i32 = if scf_slot < 39 {
                        *scf.add(scf_slot) as i32
                    } else {
                        0
                    };
                    let sbg = *subblock_gain.add(win) as i32 * 8;
                    let exp_q2 = ((sf_val as i32) << scf_shift) + sbg - gain_exp;
                    let mut k: usize = 0;
                    while k < w {
                        if pos + k >= GRANULE_SAMPLES {
                            break;
                        }
                        *freq.add(pos + k) = l3_requant_line(*is.add(pos + k), exp_q2);
                        k += 1;
                    }
                    pos += w;
                    win += 1;
                }
                scf_base += 3;
                sfb_short += 1;
            }
            while pos < GRANULE_SAMPLES {
                *freq.add(pos) = 0;
                pos += 1;
            }
        } else {
            // LONG BLOCK (block_type 0/1/3 with no mixed flag).
            let long_table = get_sfb_table(sample_rate);
            let mut pos: usize = 0;
            let mut sfb: usize = 0;
            while sfb < 22 {
                let a = *long_table.add(sfb);
                let b = *long_table.add(sfb + 1);
                let w = b - a;
                let sf_val: i32 = if sfb < 39 { *scf.add(sfb) as i32 } else { 0 };
                let sf_eff = if preflag && sfb < 21 {
                    sf_val + *PRETAB.as_ptr().add(sfb)
                } else {
                    sf_val
                };
                let exp_q2 = ((sf_eff as i32) << scf_shift) - gain_exp;
                let mut k: usize = 0;
                while k < w {
                    if pos + k >= GRANULE_SAMPLES {
                        break;
                    }
                    *freq.add(pos + k) = l3_requant_line(*is.add(pos + k), exp_q2);
                    k += 1;
                }
                pos += w;
                sfb += 1;
            }
            while pos < GRANULE_SAMPLES {
                *freq.add(pos) = 0;
                pos += 1;
            }
        }
    }
}

// ============================================================================
// Section 8: MS stereo (just add/subtract; the 1/sqrt(2) is in the gain_exp)
// ============================================================================

fn process_ms_stereo(freq_lines: *mut i32) {
    unsafe {
        let right = freq_lines.add(GRANULE_SAMPLES);
        let mut i: usize = 0;
        while i < GRANULE_SAMPLES {
            let m = *freq_lines.add(i);
            let s = *right.add(i);
            *freq_lines.add(i) = m + s;
            *right.add(i) = m - s;
            i += 1;
        }
    }
}

// ============================================================================
// Section 8b: Intensity stereo (ISO 11172-3 §2.4.3.4.9.3, ISO 13818-3
// §2.4.3.2), with mid/side on the bands below the intensity region
// ============================================================================

const ONE_Q30: i32 = 1 << 30;
const SQRT2_Q30: i32 = 1518500250; // round(sqrt(2) × 2^30)

// MPEG-1 intensity positions: the left channel's share of the coded
// signal, k_L(p) = round(tan(pπ/12) / (1 + tan(pπ/12)) × 2^30); the right
// channel's is k_L(6 - p). Position 7 is illegal.
static IS_K_MPEG1: [i32; 7] = [
    0, 226908346, 393016785, 536870912, 680725039, 846833478, 1073741824,
];

/// The (left, right) gains, Q30, of an intensity band at position `pos`, or
/// `None` for an illegal position (the band is then coded as mid/side or
/// left/right). `lsf_shift` is `None` for MPEG-1, and for LSF the
/// intensity_scale bit (scalefac_compress & 1): the LSF gain is io^n with
/// io = 2^(-1/4) or 2^(-1/2), n = (pos + 1) / 2, on the left for odd
/// positions and on the right for even ones. An LSF band's illegal position
/// is 2^slen - 1, its largest; a band coded with no bits (slen 0) is at
/// position 0, which is legal. (ffmpeg instead takes every position below
/// 16 as legal and every one above as illegal; the two agree below
/// min(16, 2^slen - 1).) With mid/side on, the dequantiser
/// already scaled both channels by 1/√2, which an intensity band undoes.
fn is_gains(pos: u8, slen: u8, lsf_shift: Option<u32>, ms: bool) -> Option<(i32, i32)> {
    let (kl, kr) = match lsf_shift {
        None => {
            if pos >= 7 {
                return None;
            }
            unsafe {
                (
                    *IS_K_MPEG1.as_ptr().add(pos as usize),
                    *IS_K_MPEG1.as_ptr().add(6 - pos as usize),
                )
            }
        }
        Some(sh) => {
            if slen > 0 && (pos as u32) + 1 == 1u32 << slen {
                return None;
            }
            // n quarter steps of attenuation: 2^(-n/4) from the Q31
            // quarter-step table, shifted down to Q30 and by whole steps.
            let n = (((pos as u32) + 1) >> 1) << sh;
            let frac = unsafe { *G_EXPFRAC.as_ptr().add((n & 3) as usize) } as u64;
            let shift = 1 + (n >> 2);
            let k = ((frac + (1u64 << (shift - 1))) >> shift) as i32;
            if pos == 0 {
                (ONE_Q30, ONE_Q30)
            } else if pos & 1 != 0 {
                (k, ONE_Q30)
            } else {
                (ONE_Q30, k)
            }
        }
    };
    if ms {
        Some((mul_q30(kl, SQRT2_Q30), mul_q30(kr, SQRT2_Q30)))
    } else {
        Some((kl, kr))
    }
}

/// Whether any of the right channel's quantised lines in a band is non-zero.
fn band_nonzero(q: *const i32, start: usize, len: usize) -> bool {
    let mut j = 0;
    while j < len {
        if unsafe { *q.add(start + j) } != 0 {
            return true;
        }
        j += 1;
    }
    false
}

/// One band of a joint-stereo granule: intensity at `gains` (the left
/// channel's lines carry the signal), else mid/side when it is on, else
/// left/right as coded.
fn stereo_band(fl: *mut i32, start: usize, len: usize, gains: Option<(i32, i32)>, ms: bool) {
    unsafe {
        let right = fl.add(GRANULE_SAMPLES);
        let mut j = start;
        while j < start + len {
            let l = *fl.add(j);
            let r = *right.add(j);
            match gains {
                Some((kl, kr)) => {
                    *fl.add(j) = mul_q30(l, kl);
                    *right.add(j) = mul_q30(l, kr);
                }
                None if ms => {
                    *fl.add(j) = l + r;
                    *right.add(j) = l - r;
                }
                None => {}
            }
            j += 1;
        }
    }
}

/// Intensity stereo over one granule, laid out by the right channel's
/// blocks. Working down from the top band, a band is in the intensity
/// region until the first band whose right-channel lines are not all zero
/// (per window for short bands); from there down every band is mid/side or
/// left/right. A band's position is its right-channel scalefactor; the top
/// band, which has none, takes the one below it.
fn process_intensity_stereo(
    fl: *mut i32,
    right_q: *const i32,
    scf_r: *const u8,
    is_slen: *const u8,
    block_type: u8,
    mixed: bool,
    sample_rate: u32,
    ms: bool,
    lsf_shift: Option<u32>,
) {
    unsafe {
        let long_table = get_sfb_table(sample_rate);
        let lsf = lsf_shift.is_some();
        let mut pos = GRANULE_SAMPLES;
        let mut nonzero = false;
        let long_end = if block_type == 2 {
            let (short_start, long_end) = if mixed {
                (3usize, mixed_long_sfbs(lsf))
            } else {
                (0, 0)
            };
            let widths = get_sfb_short_widths(sample_rate);
            let mut found = [false; 3];
            let mut sfb: usize = 13;
            while sfb > short_start {
                sfb -= 1;
                let w = *widths.add(sfb) as usize;
                let src = if sfb == 12 { 11 } else { sfb };
                let slot = long_end + (src - short_start) * 3;
                let mut win: usize = 3;
                while win > 0 {
                    win -= 1;
                    pos -= w;
                    let mut gains = None;
                    if !found[win] {
                        if band_nonzero(right_q, pos, w) {
                            found[win] = true;
                        } else {
                            gains = is_gains(
                                *scf_r.add(slot + win),
                                *is_slen.add(slot + win),
                                lsf_shift,
                                ms,
                            );
                        }
                    }
                    stereo_band(fl, pos, w, gains, ms);
                }
            }
            nonzero = found[0] || found[1] || found[2];
            long_end
        } else {
            22
        };
        let mut sfb = long_end;
        while sfb > 0 {
            sfb -= 1;
            let a = *long_table.add(sfb);
            let w = *long_table.add(sfb + 1) - a;
            pos = a;
            let mut gains = None;
            if !nonzero {
                if band_nonzero(right_q, a, w) {
                    nonzero = true;
                } else {
                    let src = if sfb == 21 { 20 } else { sfb };
                    gains = is_gains(*scf_r.add(src), *is_slen.add(src), lsf_shift, ms);
                }
            }
            stereo_band(fl, pos, w, gains, ms);
        }
    }
}

// ============================================================================
// Section 9: Reorder short blocks (window-interleave at stride 3)
// ============================================================================

/// Reorder short-block spectral values from SFB-sequential to window-interleaved.
/// Uses `scratch` as temporary (must be ≥ 540 samples / 576 to be safe).
fn reorder_short(
    grbuf: *mut i32,
    scratch: *mut i32,
    sfb_widths: *const u8,
    nbands_to_reorder: usize,
) {
    unsafe {
        let mut src = grbuf;
        let mut dst_count: usize = 0;
        let mut wi: usize = 0;
        let samples_left = nbands_to_reorder * 18; // safety bound
        loop {
            let len = *sfb_widths.add(wi) as usize;
            if len == 0 {
                break;
            }
            if dst_count + 3 * len > samples_left {
                break;
            }
            let mut i: usize = 0;
            while i < len {
                *scratch.add(dst_count) = *src.add(i);
                *scratch.add(dst_count + 1) = *src.add(len + i);
                *scratch.add(dst_count + 2) = *src.add(2 * len + i);
                dst_count += 3;
                i += 1;
            }
            src = src.add(3 * len);
            wi += 1;
        }
        let mut i: usize = 0;
        while i < dst_count {
            *grbuf.add(i) = *scratch.add(i);
            i += 1;
        }
    }
}

// ============================================================================
// Section 10: Antialiasing butterflies (ISO 11172-3 §2.4.3.4)
// ============================================================================

// minimp3 g_aa[0] = cs, g_aa[1] = ca, from the ISO coefficients
// c[i] = {-0.6, -0.535, -0.33, -0.185, -0.095, -0.041, -0.0142, -0.0037}:
// AA_CS[i] = round(1 / sqrt(1 + c[i]^2) × 2^30),
// AA_CA[i] = round(|c[i]| / sqrt(1 + c[i]^2) × 2^30).
static AA_CS: [i32; 8] = [
    920726018, 946763260, 1019655998, 1055826004, 1068929116, 1072840480, 1073633586, 1073734474,
];
static AA_CA: [i32; 8] = [
    552435611, 506518344, 336486479, 195327811, 101548266, 43986460, 15245597, 3972818,
];

fn antialias_butterflies(freq: *mut i32, nbands: usize) {
    // nbands = number of butterfly pairs to perform.
    // Pair n acts on subband seam between subband n and n+1 (lines 17±i, 18+i).
    unsafe {
        let mut sb: usize = 0;
        while sb < nbands {
            let base = sb * 18;
            let mut i: usize = 0;
            while i < 8 {
                let upper_idx = base + 17 - i; // d in minimp3
                let lower_idx = base + 18 + i; // u in minimp3
                if lower_idx >= GRANULE_SAMPLES {
                    break;
                }
                let u = *freq.add(lower_idx) as i64;
                let d = *freq.add(upper_idx) as i64;
                let cs = *AA_CS.as_ptr().add(i) as i64;
                let ca = *AA_CA.as_ptr().add(i) as i64;
                *freq.add(lower_idx) = round_q30(u * cs - d * ca);
                *freq.add(upper_idx) = round_q30(u * ca + d * cs);
                i += 1;
            }
            sb += 1;
        }
    }
}

// ============================================================================
// Section 11: IMDCT (long-36 and short-12)
// ============================================================================

// minimp3 g_twid9: G_TWID9[i] = round(cos((17 - 2i)π/72) × 2^30) and
// G_TWID9[9 + i] = round(sin((17 - 2i)π/72) × 2^30), i in 0..9.
static G_TWID9: [i32; 18] = [
    791645512, 851856663, 905584669, 952420630, 992008094, 1024045778, 1048289855, 1064555814,
    1072719860, 725409462, 653652607, 576921062, 495798798, 410903207, 322880394, 232400266,
    140151432, 46835961,
];

// The windows of ISO 11172-3 §2.4.3.4.10.3, in Q30, one per block type, each
// applied to its own block's 36 IMDCT outputs. minimp3 instead windows the
// previous granule's tail with the current block's window, which is exact
// only for the block sequences an encoder should emit and not for the long
// subbands of a mixed block; holding the tail windowed (`Mp3State::overlap`)
// makes every sequence exact.
//   normal (block_type 0): round(sin(π/36 (n + 1/2)) × 2^30), n in 0..36
//   start (1): normal for n < 18, 1.0 for 18..24,
//     round(sin(π/12 (n - 18 + 1/2)) × 2^30) for 24..30, 0 for 30..36
//   stop (3): 0 for n < 6, round(sin(π/12 (n - 6 + 1/2)) × 2^30) for 6..12,
//     1.0 for 12..18, normal for 18..36
//   short (2), one 12-point window: round(sin(π/12 (n + 1/2)) × 2^30)
#[rustfmt::skip]
static WIN_LONG: [[i32; 36]; 3] = [
    [
        46835961, 140151432, 232400266, 322880394, 410903207, 495798798, 576921062, 653652607,
        725409462, 791645512, 851856663, 905584669, 952420630, 992008094, 1024045778, 1048289855,
        1064555814, 1072719860, 1072719860, 1064555814, 1048289855, 1024045778, 992008094,
        952420630, 905584669, 851856663, 791645512, 725409462, 653652607, 576921062, 495798798,
        410903207, 322880394, 232400266, 140151432, 46835961,
    ],
    [
        46835961, 140151432, 232400266, 322880394, 410903207, 495798798, 576921062, 653652607,
        725409462, 791645512, 851856663, 905584669, 952420630, 992008094, 1024045778, 1048289855,
        1064555814, 1072719860, 1073741824, 1073741824, 1073741824, 1073741824, 1073741824,
        1073741824, 1064555814, 992008094, 851856663, 653652607, 410903207, 140151432, 0, 0, 0, 0,
        0, 0,
    ],
    [
        0, 0, 0, 0, 0, 0, 140151432, 410903207, 653652607, 851856663, 992008094, 1064555814,
        1073741824, 1073741824, 1073741824, 1073741824, 1073741824, 1073741824, 1072719860,
        1064555814, 1048289855, 1024045778, 992008094, 952420630, 905584669, 851856663, 791645512,
        725409462, 653652607, 576921062, 495798798, 410903207, 322880394, 232400266, 140151432,
        46835961,
    ],
];
static WIN_SHORT: [i32; 12] = [
    140151432, 410903207, 653652607, 851856663, 992008094, 1064555814, 1064555814, 992008094,
    851856663, 653652607, 410903207, 140151432,
];

/// The long window of a block type (0 normal, 1 start, 3 stop).
fn long_window(block_type: u8) -> *const i32 {
    let i = match block_type {
        1 => 1,
        3 => 2,
        _ => 0,
    };
    unsafe { (*WIN_LONG.as_ptr().add(i)).as_ptr() }
}

/// A subband's output sample: the previous block's windowed tail plus this
/// block's windowed head, saturated at `SUBBAND_MAX` (the synthesis clamps
/// there anyway) so that no block sequence leaves `i32`.
#[inline(always)]
fn add_tail(tail: i32, head: i64) -> i32 {
    (tail as i64 + head).clamp(-(SUBBAND_MAX as i64), SUBBAND_MAX as i64) as i32
}

// Rotation constants of the 9- and 3-point transforms, round(cos(θ) × 2^30).
const COS_PI_9: i32 = 1008987269; // cos(π/9)
const COS_2PI_9: i32 = 822533958; // cos(2π/9)
const COS_4PI_9: i32 = 186453311; // cos(4π/9)
const COS_PI_6: i32 = 929887697; // cos(π/6)
const COS_PI_18: i32 = 1057429273; // cos(π/18)
const COS_5PI_18: i32 = 690187940; // cos(5π/18)
const COS_7PI_18: i32 = 367241333; // cos(7π/18)

/// 9-point DCT-III used by IMDCT-36. Mirrors minimp3 L3_dct3_9.
#[inline]
fn l3_dct3_9(y: *mut i32) {
    unsafe {
        let mut s0 = *y.add(0);
        let s2 = *y.add(2);
        let mut s4 = *y.add(4);
        let mut s6 = *y.add(6);
        let mut s8 = *y.add(8);

        let t0 = s0 + half(s6);
        s0 -= s6;
        let t4 = mul_q30(s4 + s2, COS_PI_9);
        let t2 = mul_q30(s8 + s2, COS_2PI_9);
        s6 = mul_q30(s4 - s8, COS_4PI_9);
        s4 += s8 - s2;

        let s2_new = s0 - half(s4);
        *y.add(4) = s4 + s0;
        s8 = t0 - t2 + s6;
        s0 = t0 - t4 + t2;
        s4 = t0 + t4 - s6;

        let s1 = *y.add(1);
        let mut s3 = *y.add(3);
        let s5 = *y.add(5);
        let s7 = *y.add(7);

        s3 = mul_q30(s3, COS_PI_6);
        let t0b = mul_q30(s5 + s1, COS_PI_18);
        let t4b = mul_q30(s5 - s7, COS_7PI_18);
        let t2b = mul_q30(s1 + s7, COS_5PI_18);
        let s1_new = mul_q30(s1 - s5 - s7, COS_PI_6);

        let s5_new = t0b - s3 - t2b;
        let s7_new = t4b - s3 - t0b;
        let s3_new = t4b + s3 - t2b;

        *y.add(0) = s4 - s7_new;
        *y.add(1) = s2_new + s1_new;
        *y.add(2) = s0 - s3_new;
        *y.add(3) = s8 + s5_new;
        *y.add(5) = s8 - s5_new;
        *y.add(6) = s0 + s3_new;
        *y.add(7) = s2_new - s1_new;
        *y.add(8) = s4 + s7_new;
    }
}

/// IMDCT-36 with windowing and overlap-add, `nbands` subbands of 18 lines,
/// each with 18 tail samples in `overlap`. The transform is minimp3's
/// L3_imdct36; its outputs, unwindowed, are x[i] = -sum_i, x[17 - i] = sum_i
/// (the head) and x[18 + i] = x[35 - i] = tail_i, i in 0..9, which `window`
/// (this block's) weights before the head joins the stored tail and the
/// tail is stored.
fn l3_imdct36(grbuf: *mut i32, overlap: *mut i32, window: *const i32, nbands: usize) {
    unsafe {
        let mut gr = grbuf;
        let mut ov = overlap;
        let mut j: usize = 0;
        while j < nbands {
            let mut co = [0i32; 9];
            let mut si = [0i32; 9];

            *co.as_mut_ptr().add(0) = -(*gr.add(0));
            *si.as_mut_ptr().add(0) = *gr.add(17);
            let mut i: usize = 0;
            while i < 4 {
                let i4 = i << 2;
                *si.as_mut_ptr().add(8 - (i << 1)) = *gr.add(i4 + 1) - *gr.add(i4 + 2);
                *co.as_mut_ptr().add(1 + (i << 1)) = *gr.add(i4 + 1) + *gr.add(i4 + 2);
                *si.as_mut_ptr().add(7 - (i << 1)) = *gr.add(i4 + 4) - *gr.add(i4 + 3);
                *co.as_mut_ptr().add(2 + (i << 1)) = -(*gr.add(i4 + 3) + *gr.add(i4 + 4));
                i += 1;
            }

            l3_dct3_9(co.as_mut_ptr());
            l3_dct3_9(si.as_mut_ptr());

            *si.as_mut_ptr().add(1) = -*si.as_ptr().add(1);
            *si.as_mut_ptr().add(3) = -*si.as_ptr().add(3);
            *si.as_mut_ptr().add(5) = -*si.as_ptr().add(5);
            *si.as_mut_ptr().add(7) = -*si.as_ptr().add(7);

            let twid = G_TWID9.as_ptr();
            let mut i: usize = 0;
            while i < 9 {
                let co_i = *co.as_ptr().add(i) as i64;
                let si_i = *si.as_ptr().add(i) as i64;
                let tw_c = *twid.add(i) as i64;
                let tw_s = *twid.add(9 + i) as i64;
                let sum = round_q30(co_i * tw_s + si_i * tw_c) as i64;
                let tail = round_q30(co_i * tw_c - si_i * tw_s) as i64;
                let head_lo = round_q30(-sum * *window.add(i) as i64) as i64;
                let head_hi = round_q30(sum * *window.add(17 - i) as i64) as i64;
                *gr.add(i) = add_tail(*ov.add(i), head_lo);
                *gr.add(17 - i) = add_tail(*ov.add(17 - i), head_hi);
                *ov.add(i) = round_q30(tail * *window.add(18 + i) as i64);
                *ov.add(17 - i) = round_q30(tail * *window.add(35 - i) as i64);
                i += 1;
            }

            gr = gr.add(18);
            ov = ov.add(18);
            j += 1;
        }
    }
}

/// 3-point IDCT used by IMDCT-12 (mirrors minimp3 L3_idct3).
#[inline]
fn l3_idct3(x0: i32, x1: i32, x2: i32, dst: *mut i32) {
    unsafe {
        let m1 = mul_q30(x1, COS_PI_6);
        let a1 = x0 - half(x2);
        *dst.add(1) = x0 + x2;
        *dst.add(0) = a1 + m1;
        *dst.add(2) = a1 - m1;
    }
}

/// IMDCT-12 of one short window (minimp3 L3_imdct12's transform): reads the
/// window's six lines at stride 3 from `x` and adds its 12 windowed outputs
/// into `acc`. Unwindowed they are y[i] = -sum_i, y[5 - i] = sum_i and
/// y[6 + i] = y[11 - i] = tail_i, i in 0..3.
fn l3_imdct12(x: *const i32, acc: *mut i64) {
    unsafe {
        // minimp3 g_twid3 in Q30: round(cos(kπ/24) × 2^30) for k = 5, 3, 1,
        // then round(sin(kπ/24) × 2^30) for k = 5, 3, 1.
        const TW0: i32 = 851856663;
        const TW1: i32 = 992008094;
        const TW2: i32 = 1064555814;
        const TW3: i32 = 653652607;
        const TW4: i32 = 410903207;
        const TW5: i32 = 140151432;

        let mut co = [0i32; 3];
        let mut si = [0i32; 3];

        l3_idct3(
            -*x.add(0),
            *x.add(6) + *x.add(3),
            *x.add(12) + *x.add(9),
            co.as_mut_ptr(),
        );
        l3_idct3(
            *x.add(15),
            *x.add(12) - *x.add(9),
            *x.add(6) - *x.add(3),
            si.as_mut_ptr(),
        );
        *si.as_mut_ptr().add(1) = -*si.as_ptr().add(1);

        let twid = [TW0, TW1, TW2, TW3, TW4, TW5];
        let tw = twid.as_ptr();
        let win = WIN_SHORT.as_ptr();
        let mut i: usize = 0;
        while i < 3 {
            let co_i = *co.as_ptr().add(i) as i64;
            let si_i = *si.as_ptr().add(i) as i64;
            let sum = round_q30(co_i * *tw.add(3 + i) as i64 + si_i * *tw.add(i) as i64) as i64;
            let tail = round_q30(co_i * *tw.add(i) as i64 - si_i * *tw.add(3 + i) as i64) as i64;
            *acc.add(i) += round_q30(-sum * *win.add(i) as i64) as i64;
            *acc.add(5 - i) += round_q30(sum * *win.add(5 - i) as i64) as i64;
            *acc.add(6 + i) += round_q30(tail * *win.add(6 + i) as i64) as i64;
            *acc.add(11 - i) += round_q30(tail * *win.add(11 - i) as i64) as i64;
            i += 1;
        }
    }
}

/// IMDCT of short blocks for `nbands` subbands: the three windows' outputs
/// sit at offsets 6, 12 and 18 of the block's 36 (ISO 11172-3
/// §2.4.3.4.10.2), the first 18 joining the stored tail.
fn l3_imdct_short(grbuf: *mut i32, overlap: *mut i32, nbands: usize) {
    unsafe {
        let mut gr = grbuf;
        let mut ov = overlap;
        let mut j: usize = 0;
        while j < nbands {
            let mut acc = [0i64; 36];
            l3_imdct12(gr, acc.as_mut_ptr().add(6));
            l3_imdct12(gr.add(1), acc.as_mut_ptr().add(12));
            l3_imdct12(gr.add(2), acc.as_mut_ptr().add(18));
            let mut i: usize = 0;
            while i < 18 {
                *gr.add(i) = add_tail(*ov.add(i), *acc.as_ptr().add(i));
                // A tail sample is at most two windowed outputs, each within
                // the bounds of Section 5.
                *ov.add(i) = *acc.as_ptr().add(18 + i) as i32;
                i += 1;
            }
            gr = gr.add(18);
            ov = ov.add(18);
            j += 1;
        }
    }
}

/// Apply IMDCT to one granule. Long bands first (a mixed block's, with the
/// normal window), then the rest by block type.
fn process_imdct(freq: *mut i32, overlap: *mut i32, block_type: u8, n_long_bands: usize) {
    unsafe {
        if n_long_bands > 0 {
            l3_imdct36(freq, overlap, long_window(0), n_long_bands);
        }
        let remaining = SUBBANDS - n_long_bands;
        if remaining == 0 {
            return;
        }
        let gr2 = freq.add(18 * n_long_bands);
        let ov2 = overlap.add(18 * n_long_bands);
        if block_type == 2 {
            l3_imdct_short(gr2, ov2, remaining);
        } else {
            l3_imdct36(gr2, ov2, long_window(block_type), remaining);
        }
    }
}

/// L3_change_sign — negate every other sample of every other band, starting
/// from band 1 sample 1. Required by the polyphase synthesis filterbank.
fn l3_change_sign(grbuf: *mut i32) {
    unsafe {
        let mut b: usize = 1;
        while b < 32 {
            let base = b * 18;
            let mut i: usize = 1;
            while i < 18 {
                *grbuf.add(base + i) = -*grbuf.add(base + i);
                i += 2;
            }
            b += 2;
        }
    }
}

// ============================================================================
// Section 12: Synthesis filterbank (mirrors minimp3 mp3d_DCT_II / mp3d_synth*)
// ============================================================================

// minimp3 g_sec, the secants of the 32-point DCT-II's first stage, in Q27
// (the largest is 10.19): for i in 0..8,
//   G_SEC[3i]     = round(2^27 / (2 cos((31 - 2i)π/64))),
//   G_SEC[3i + 1] = round(2^27 / (2 cos((2i + 1)π/64))),
//   G_SEC[3i + 2] = round(2^27 / (2 cos((4i + 2)π/64))).
static G_SEC: [i32; 24] = [
    1367679739, 67189797, 67433575, 457361460, 67843164, 70128577, 276190692, 69182167, 76093940,
    199201203, 71275330, 86814950, 156959571, 74236348, 105784323, 130535899, 78240207, 142361749,
    112655602, 83551089, 231182936, 99929967, 90571242, 684664578,
];

// The 8-point butterflies' constants, in Q29 (the largest is 2.56).
const SQRT_HALF_Q29: i32 = 379625062; // round(sqrt(1/2) × 2^29)
const TAN_PI_16_Q29: i32 = 106790264; // round(tan(π/16) × 2^29)
const SIN_PI_8_Q29: i32 = 205451603; // round(sin(π/8) × 2^29)
const SEC_1_Q29: i32 = 273694417; // round(2^29 / (2 cos(π/16)))
const SEC_2_Q29: i32 = 290552444; // round(2^29 / (2 cos(2π/16)))
const SEC_3_Q29: i32 = 322844578; // round(2^29 / (2 cos(3π/16)))
const SEC_5_Q29: i32 = 483171056; // round(2^29 / (2 cos(5π/16)))
const SEC_6_Q29: i32 = 701455651; // round(2^29 / (2 cos(6π/16)))
const SEC_7_Q29: i32 = 1375954754; // round(2^29 / (2 cos(7π/16)))

// minimp3 g_win: the ISO synthesis window × 2^16, which ISO defines as exact
// multiples of 2^-16, so these integers are the window itself.
#[rustfmt::skip]
static G_WIN_SYNTH: [i32; 240] = [
    -1,26,-31,208,218,401,-519,2063,2000,4788,-5517,7134,5959,35640,-39336,74992,
    -1,24,-35,202,222,347,-581,2080,1952,4425,-5879,7640,5288,33791,-41176,74856,
    -1,21,-38,196,225,294,-645,2087,1893,4063,-6237,8092,4561,31947,-43006,74630,
    -1,19,-41,190,227,244,-711,2085,1822,3705,-6589,8492,3776,30112,-44821,74313,
    -1,17,-45,183,228,197,-779,2075,1739,3351,-6935,8840,2935,28289,-46617,73908,
    -1,16,-49,176,228,153,-848,2057,1644,3004,-7271,9139,2037,26482,-48390,73415,
    -2,14,-53,169,227,111,-919,2032,1535,2663,-7597,9389,1082,24694,-50137,72835,
    -2,13,-58,161,224,72,-991,2001,1414,2330,-7910,9592,70,22929,-51853,72169,
    -2,11,-63,154,221,36,-1064,1962,1280,2006,-8209,9750,-998,21189,-53534,71420,
    -2,10,-68,147,215,2,-1137,1919,1131,1692,-8491,9863,-2122,19478,-55178,70590,
    -3,9,-73,139,208,-29,-1210,1870,970,1388,-8755,9935,-3300,17799,-56778,69679,
    -3,8,-79,132,200,-57,-1283,1817,794,1095,-8998,9966,-4533,16155,-58333,68692,
    -4,7,-85,125,189,-83,-1356,1759,605,814,-9219,9959,-5818,14548,-59838,67629,
    -4,7,-91,117,177,-106,-1428,1698,402,545,-9416,9916,-7154,12980,-61289,66494,
    -5,6,-97,111,163,-127,-1498,1634,185,288,-9585,9838,-8540,11455,-62684,65290,
];

/// DCT-II on grbuf (in-place). Mirrors minimp3 mp3d_DCT_II non-SIMD path.
/// Inputs are saturated at `SUBBAND_MAX` so no intermediate leaves `i32`.
fn mp3d_dct_ii(grbuf: *mut i32, n: usize) {
    #[inline(always)]
    fn load(p: *const i32) -> i32 {
        unsafe { (*p).clamp(-SUBBAND_MAX, SUBBAND_MAX) }
    }
    unsafe {
        let mut k: usize = 0;
        while k < n {
            let y = grbuf.add(k);
            // t is [4][8]: 4 rows × 8 cols (after restructure).
            let mut t = [[0i32; 8]; 4];

            let mut i: usize = 0;
            while i < 8 {
                let x0 = load(y.add(i * 18));
                let x1 = load(y.add((15 - i) * 18));
                let x2 = load(y.add((16 + i) * 18));
                let x3 = load(y.add((31 - i) * 18));
                let t0 = x0 + x3;
                let t1 = x1 + x2;
                let t2 = mul_q27(x1 - x2, *G_SEC.as_ptr().add(3 * i + 0));
                let t3 = mul_q27(x0 - x3, *G_SEC.as_ptr().add(3 * i + 1));
                t[0][i] = t0 + t1;
                t[1][i] = mul_q27(t0 - t1, *G_SEC.as_ptr().add(3 * i + 2));
                t[2][i] = t3 + t2;
                t[3][i] = mul_q27(t3 - t2, *G_SEC.as_ptr().add(3 * i + 2));
                i += 1;
            }

            // 4 rounds of butterflies, one per row "block" of 8 values.
            let mut row: usize = 0;
            while row < 4 {
                let x = &mut t[row];
                let mut x0 = x[0];
                let mut x1 = x[1];
                let mut x2 = x[2];
                let mut x3 = x[3];
                let mut x4 = x[4];
                let mut x5 = x[5];
                let mut x6 = x[6];
                let mut x7 = x[7];
                let mut xt;
                xt = x0 - x7;
                x0 += x7;
                x7 = x1 - x6;
                x1 += x6;
                x6 = x2 - x5;
                x2 += x5;
                x5 = x3 - x4;
                x3 += x4;
                x4 = x0 - x3;
                x0 += x3;
                x3 = x1 - x2;
                x1 += x2;
                x[0] = x0 + x1;
                x[4] = mul_q29(x0 - x1, SQRT_HALF_Q29);
                x5 = x5 + x6;
                x6 = mul_q29(x6 + x7, SQRT_HALF_Q29);
                x7 = x7 + xt;
                x3 = mul_q29(x3 + x4, SQRT_HALF_Q29);
                x5 = x5 - mul_q29(x7, TAN_PI_16_Q29); // rotate by PI/8
                x7 = x7 + mul_q29(x5, SIN_PI_8_Q29);
                x5 = x5 - mul_q29(x7, TAN_PI_16_Q29);
                let x0b = xt - x6;
                xt = xt + x6;
                x[1] = mul_q29(xt + x7, SEC_1_Q29);
                x[2] = mul_q29(x4 + x3, SEC_2_Q29);
                x[3] = mul_q29(x0b - x5, SEC_3_Q29);
                x[5] = mul_q29(x0b + x5, SEC_5_Q29);
                x[6] = mul_q29(x4 - x3, SEC_6_Q29);
                x[7] = mul_q29(xt - x7, SEC_7_Q29);
                row += 1;
            }

            // Write back in the bit-reversed layout minimp3 uses.
            let mut yp = y;
            let mut i: usize = 0;
            while i < 7 {
                *yp.add(0 * 18) = t[0][i];
                *yp.add(1 * 18) = t[2][i] + t[3][i] + t[3][i + 1];
                *yp.add(2 * 18) = t[1][i] + t[1][i + 1];
                *yp.add(3 * 18) = t[2][i + 1] + t[3][i] + t[3][i + 1];
                yp = yp.add(4 * 18);
                i += 1;
            }
            *yp.add(0 * 18) = t[0][7];
            *yp.add(1 * 18) = t[2][7] + t[3][7];
            *yp.add(2 * 18) = t[1][7];
            *yp.add(3 * 18) = t[3][7];

            k += 1;
        }
    }
}

/// A synthesis accumulator (PCM × 2^FRAC_BITS) to int16: rounded to nearest,
/// clipped to the int16 range.
#[inline]
fn mp3d_scale_pcm(acc: i64) -> i16 {
    let s = (acc + (1 << (FRAC_BITS - 1))) >> FRAC_BITS;
    if s > 32767 {
        32767
    } else if s < -32768 {
        -32768
    } else {
        s as i16
    }
}

fn mp3d_synth_pair(pcm: *mut i16, nch: usize, z: *const i32) {
    unsafe {
        let zv = |k: usize| *z.add(k * 64) as i64;
        let mut a: i64;
        a = (zv(14) - zv(0)) * 29;
        a += (zv(1) + zv(13)) * 213;
        a += (zv(12) - zv(2)) * 459;
        a += (zv(3) + zv(11)) * 2037;
        a += (zv(10) - zv(4)) * 5153;
        a += (zv(5) + zv(9)) * 6574;
        a += (zv(8) - zv(6)) * 37489;
        a += zv(7) * 75038;
        *pcm = mp3d_scale_pcm(a);

        let z2 = z.add(2);
        let zv2 = |k: usize| *z2.add(k * 64) as i64;
        a = zv2(14) * 104;
        a += zv2(12) * 1567;
        a += zv2(10) * 9727;
        a += zv2(8) * 64019;
        a += zv2(6) * -9975;
        a += zv2(4) * -45;
        a += zv2(2) * 146;
        a += zv2(0) * -5;
        *pcm.add(16 * nch) = mp3d_scale_pcm(a);
    }
}

fn mp3d_synth(xl: *mut i32, dstl: *mut i16, nch: usize, lins: *mut i32) {
    unsafe {
        let xr = xl.add(576 * (nch - 1));
        let dstr = dstl.add(nch - 1);
        let zlin = lins.add(15 * 64);
        let w = G_WIN_SYNTH.as_ptr();

        *zlin.add(4 * 15) = *xl.add(18 * 16);
        *zlin.add(4 * 15 + 1) = *xr.add(18 * 16);
        *zlin.add(4 * 15 + 2) = *xl;
        *zlin.add(4 * 15 + 3) = *xr;
        *zlin.add(4 * 31) = *xl.add(1 + 18 * 16);
        *zlin.add(4 * 31 + 1) = *xr.add(1 + 18 * 16);
        *zlin.add(4 * 31 + 2) = *xl.add(1);
        *zlin.add(4 * 31 + 3) = *xr.add(1);

        mp3d_synth_pair(dstr, nch, lins.add(4 * 15 + 1));
        mp3d_synth_pair(dstr.add(32 * nch), nch, lins.add(4 * 15 + 64 + 1));
        mp3d_synth_pair(dstl, nch, lins.add(4 * 15));
        mp3d_synth_pair(dstl.add(32 * nch), nch, lins.add(4 * 15 + 64));

        let mut i: isize = 14;
        let mut wp = w; // walking pointer into G_WIN_SYNTH
        while i >= 0 {
            let iu = i as usize;
            *zlin.add(4 * iu) = *xl.add(18 * (31 - iu));
            *zlin.add(4 * iu + 1) = *xr.add(18 * (31 - iu));
            *zlin.add(4 * iu + 2) = *xl.add(1 + 18 * (31 - iu));
            *zlin.add(4 * iu + 3) = *xr.add(1 + 18 * (31 - iu));
            *zlin.add(4 * (iu + 16)) = *xl.add(1 + 18 * (1 + iu));
            *zlin.add(4 * (iu + 16) + 1) = *xr.add(1 + 18 * (1 + iu));
            *zlin.offset(4 * (i - 16) + 2) = *xl.add(18 * (1 + iu));
            *zlin.offset(4 * (i - 16) + 3) = *xr.add(18 * (1 + iu));

            // Accumulators in PCM × 2^FRAC_BITS: 16 products of a sample
            // (< 2^31) and a window tap (< 2^17) stay far inside i64.
            let mut a = [0i64; 4];
            let mut b = [0i64; 4];

            // 8 unrolled stages (S0, S2, S1, S2, S1, S2, S1, S2)
            macro_rules! load_k {
                ($k:expr) => {{
                    let w0 = *wp as i64;
                    let w1 = *wp.add(1) as i64;
                    let vz = zlin.offset(4 * i - ($k as isize) * 64);
                    let vy = zlin.offset(4 * i - (15 - $k as isize) * 64);
                    wp = wp.add(2);
                    (w0, w1, vz, vy)
                }};
            }

            // S0(0): initial assign (b = vz*w1 + vy*w0, a = vz*w0 - vy*w1)
            {
                let (w0, w1, vz, vy) = load_k!(0);
                let mut j: usize = 0;
                while j < 4 {
                    let vzj = *vz.add(j) as i64;
                    let vyj = *vy.add(j) as i64;
                    b[j] = vzj * w1 + vyj * w0;
                    a[j] = vzj * w0 - vyj * w1;
                    j += 1;
                }
            }
            // S2(1): b += vz*w1 + vy*w0; a += vy*w1 - vz*w0
            {
                let (w0, w1, vz, vy) = load_k!(1);
                let mut j: usize = 0;
                while j < 4 {
                    let vzj = *vz.add(j) as i64;
                    let vyj = *vy.add(j) as i64;
                    b[j] += vzj * w1 + vyj * w0;
                    a[j] += vyj * w1 - vzj * w0;
                    j += 1;
                }
            }
            // S1(2): b += vz*w1 + vy*w0; a += vz*w0 - vy*w1
            {
                let (w0, w1, vz, vy) = load_k!(2);
                let mut j: usize = 0;
                while j < 4 {
                    let vzj = *vz.add(j) as i64;
                    let vyj = *vy.add(j) as i64;
                    b[j] += vzj * w1 + vyj * w0;
                    a[j] += vzj * w0 - vyj * w1;
                    j += 1;
                }
            }
            // S2(3)
            {
                let (w0, w1, vz, vy) = load_k!(3);
                let mut j: usize = 0;
                while j < 4 {
                    let vzj = *vz.add(j) as i64;
                    let vyj = *vy.add(j) as i64;
                    b[j] += vzj * w1 + vyj * w0;
                    a[j] += vyj * w1 - vzj * w0;
                    j += 1;
                }
            }
            // S1(4)
            {
                let (w0, w1, vz, vy) = load_k!(4);
                let mut j: usize = 0;
                while j < 4 {
                    let vzj = *vz.add(j) as i64;
                    let vyj = *vy.add(j) as i64;
                    b[j] += vzj * w1 + vyj * w0;
                    a[j] += vzj * w0 - vyj * w1;
                    j += 1;
                }
            }
            // S2(5)
            {
                let (w0, w1, vz, vy) = load_k!(5);
                let mut j: usize = 0;
                while j < 4 {
                    let vzj = *vz.add(j) as i64;
                    let vyj = *vy.add(j) as i64;
                    b[j] += vzj * w1 + vyj * w0;
                    a[j] += vyj * w1 - vzj * w0;
                    j += 1;
                }
            }
            // S1(6)
            {
                let (w0, w1, vz, vy) = load_k!(6);
                let mut j: usize = 0;
                while j < 4 {
                    let vzj = *vz.add(j) as i64;
                    let vyj = *vy.add(j) as i64;
                    b[j] += vzj * w1 + vyj * w0;
                    a[j] += vzj * w0 - vyj * w1;
                    j += 1;
                }
            }
            // S2(7)
            {
                let (w0, w1, vz, vy) = load_k!(7);
                let mut j: usize = 0;
                while j < 4 {
                    let vzj = *vz.add(j) as i64;
                    let vyj = *vy.add(j) as i64;
                    b[j] += vzj * w1 + vyj * w0;
                    a[j] += vyj * w1 - vzj * w0;
                    j += 1;
                }
            }

            *dstr.add((15 - iu) * nch) = mp3d_scale_pcm(a[1]);
            *dstr.add((17 + iu) * nch) = mp3d_scale_pcm(b[1]);
            *dstl.add((15 - iu) * nch) = mp3d_scale_pcm(a[0]);
            *dstl.add((17 + iu) * nch) = mp3d_scale_pcm(b[0]);
            *dstr.add((47 - iu) * nch) = mp3d_scale_pcm(a[3]);
            *dstr.add((49 + iu) * nch) = mp3d_scale_pcm(b[3]);
            *dstl.add((47 - iu) * nch) = mp3d_scale_pcm(a[2]);
            *dstl.add((49 + iu) * nch) = mp3d_scale_pcm(b[2]);

            i -= 1;
        }
    }
}

fn mp3d_synth_granule(
    qmf_state: *mut i32,
    grbuf: *mut i32,
    nbands: usize,
    nch: usize,
    pcm: *mut i16,
    lins: *mut i32,
) {
    unsafe {
        let mut ch: usize = 0;
        while ch < nch {
            mp3d_dct_ii(grbuf.add(576 * ch), nbands);
            ch += 1;
        }

        let mut idx: usize = 0;
        while idx < 15 * 64 {
            *lins.add(idx) = *qmf_state.add(idx);
            idx += 1;
        }

        let mut i: usize = 0;
        while i < nbands {
            mp3d_synth(grbuf.add(i), pcm.add(32 * nch * i), nch, lins.add(i * 64));
            i += 2;
        }

        if nch == 1 {
            let mut k: usize = 0;
            while k < 15 * 64 {
                *qmf_state.add(k) = *lins.add(nbands * 64 + k);
                k += 2;
            }
        } else {
            let mut k: usize = 0;
            while k < 15 * 64 {
                *qmf_state.add(k) = *lins.add(nbands * 64 + k);
                k += 1;
            }
        }
    }
}

// ============================================================================
// Section 13: Mp3State struct + helpers
// ============================================================================

#[repr(C)]
pub struct Mp3State {
    pub syscalls: *const SyscallTable,
    pub input: super::input::Input,
    pub out_chan: i32,
    pending_out: u16,
    pending_offset: u16,
    io_buf: [u8; IO_BUF_SIZE],
    /// Bytes of `io_buf` read but not yet used: `[io_off, io_len)`. A read
    /// while syncing can run past the frame it finds (any frame shorter than
    /// `IO_BUF_SIZE`), and those bytes are the next frame's start.
    io_off: u16,
    io_len: u16,
    io_buf_out: [u8; IO_BUF_SIZE],

    // Frame accumulation
    frame_buf: [u8; 1500],
    frame_pos: usize,
    frame_size: usize,

    // Audio info
    sample_rate: u32,
    channels: u8,
    channel_mode: u8,
    mode_extension: u8,
    has_crc: u8,
    /// The current frame is MPEG-2 or MPEG-2.5 (lower sampling
    /// frequencies): one granule, LSF side information and scalefactors.
    lsf: u8,

    // State machine
    phase: Mp3Phase,
    id3_skip: u32,

    // Side info
    si_main_data_begin: u16,
    si_private_bits: u8,
    si_scfsi: [u8; 8],

    // Granule info: [gr][ch] flattened
    gi_part2_3_length: [u16; 4],
    gi_big_values: [u16; 4],
    gi_global_gain: [u8; 4],
    gi_scalefac_compress: [u16; 4],
    gi_window_switching: [u8; 4],
    gi_block_type: [u8; 4],
    gi_mixed_block: [u8; 4],
    gi_table_select: [u8; 12],
    gi_subblock_gain: [u8; 12],
    gi_region0_count: [u8; 4],
    gi_region1_count: [u8; 4],
    gi_preflag: [u8; 4],
    gi_scalefac_scale: [u8; 4],
    gi_count1table_select: [u8; 4],

    // Scalefactors: [2 granules][2 channels][39 bands] flattened = 156
    scalefactors: [u8; 156],
    /// LSF intensity stereo: the slen each right-channel scalefactor slot
    /// was read with, whose largest value marks an illegal position.
    is_slen: [u8; 39],

    // Huffman decoded integer values (per granule/channel, reused)
    huff_values: [i32; 576],

    // Frequency lines after requantization: [2 channels][576] flattened
    // (sample format, Section 5)
    freq_lines: [i32; 1152],

    // IMDCT overlap: each subband's windowed tail, [2 channels][32 × 18]
    overlap: [i32; 1152],

    // Synthesis QMF history (shared across channels in mp3d_synth interleave)
    qmf_state: [i32; 960],
    // Synthesis working buffer: (18+15)*64 = 2112 samples
    lins: [i32; 2112],

    // Output buffer: stereo interleaved
    out_buf: [i16; 2304],
    out_pos: u16,
    out_len: u16,

    frame_count: u32,

    // Bit reservoir
    main_data: [u8; 2048],
    main_data_len: u16,
    main_data_bit_pos: u16,
    reservoir: [u8; 512],
    reservoir_len: u16,

    last_sent_rate: u32,
    underrun_count: u32,
}

#[inline(always)]
fn gi_idx(gr: usize, ch: usize) -> usize {
    gr * 2 + ch
}

#[inline(always)]
fn sf_idx(gr: usize, ch: usize, band: usize) -> usize {
    gr * 78 + ch * 39 + band
}

// ============================================================================
// Section 13b: Layer probe (compile-time gated; off in shipped builds)
//
// Set MP3_PROBE=1 at codec build time to emit [probe] dev_log lines that
// dump per-granule layer state at each MP3 pipeline boundary. The harness
// (.context/mp3_bisect/probe_mp3.py) parses these against a minimp3
// ground-truth dump (.context/mp3_bisect/minimp3_layers; build via
// `make minimp3-ref`) to locate the first layer / first frame where
// our codec disagrees with the reference. The bisection toolchain is
// gitignored under .context/ — see .context/mp3_bisect/README.md.
//
// Sample values print as the raw integers of the sample format (Section 5);
// divide by 2^FRAC_BITS to compare them with the reference's floats.
// ============================================================================

// Compile-time gate: `MP3_PROBE=1 make modules TARGET=bcm2712` enables.
// Default off — zero cost when unset.
const MP3_PROBE: bool = option_env!("MP3_PROBE").is_some();
const MP3_PROBE_FRAME_LO: u32 = 0;
const MP3_PROBE_FRAME_HI: u32 = 200;

#[inline]
fn probe_active(frame_count: u32) -> bool {
    // `>= LO` is written out even though LO is 0 today, so that narrowing the
    // window to a later frame is a one-line constant edit rather than a code
    // edit. Spelled as a range test to say so without tripping the
    // always-true comparison lint.
    MP3_PROBE && (MP3_PROBE_FRAME_LO..=MP3_PROBE_FRAME_HI).contains(&frame_count)
}

/// A sample in the sample format as a signed decimal integer (raw, not
/// divided by 2^FRAC_BITS). Used only in probe builds.
unsafe fn fmt_i32_probe(dst: *mut u8, val: i32) -> usize {
    let mut p = 0usize;
    if val < 0 {
        *dst = b'-';
        p = 1;
    }
    p + fmt_u32_raw(dst.add(p), val.unsigned_abs())
}

/// Emit one probe line. tag is at most 6 chars.
unsafe fn probe_emit(
    sys: &SyscallTable,
    tag: &[u8],
    frame: u32,
    gr: u8,
    ch: u8,
    head_label: &[u8],
    head_val: i32,
    samples: *const i32,
    n_samples: usize,
) {
    let mut buf = [0u8; 256];
    let bp = buf.as_mut_ptr();
    let mut p = 0usize;
    // tag (left-padded with spaces, fixed 6 chars)
    let mut t = 0;
    while t < tag.len() && t < 6 {
        *bp.add(p) = tag[t];
        p += 1;
        t += 1;
    }
    while p < 6 {
        *bp.add(p) = b' ';
        p += 1;
    }
    *bp.add(p) = b' ';
    p += 1;
    *bp.add(p) = b'f';
    p += 1;
    p += fmt_u32_raw(bp.add(p), frame);
    *bp.add(p) = b' ';
    p += 1;
    *bp.add(p) = b'g';
    p += 1;
    p += fmt_u32_raw(bp.add(p), gr as u32);
    *bp.add(p) = b' ';
    p += 1;
    *bp.add(p) = b'c';
    p += 1;
    p += fmt_u32_raw(bp.add(p), ch as u32);
    if !head_label.is_empty() {
        *bp.add(p) = b' ';
        p += 1;
        let mut k = 0;
        while k < head_label.len() {
            *bp.add(p) = head_label[k];
            p += 1;
            k += 1;
        }
        p += fmt_u32_raw(bp.add(p), head_val as u32);
    }
    if !samples.is_null() && n_samples > 0 {
        let mut i = 0usize;
        while i < n_samples && p + 16 < 256 {
            *bp.add(p) = b' ';
            p += 1;
            p += fmt_i32_probe(bp.add(p), *samples.add(i));
            i += 1;
        }
    }
    dev_log(sys, 3, bp, p);
}

// ============================================================================
// Section 14: Frame decoder
// ============================================================================

fn decode_frame(s: &mut Mp3State) -> i32 {
    unsafe {
        let frame_ptr = s.frame_buf.as_ptr();
        let frame_len = s.frame_pos;

        let data_start = 4 + if s.has_crc != 0 { 2usize } else { 0 };
        let lsf = s.lsf != 0;
        let side_info_size = match (lsf, s.channels == 1) {
            (false, true) => 17usize,
            (false, false) => 32,
            (true, true) => 9,
            (true, false) => 17,
        };

        if frame_len < data_start + side_info_size {
            return -6;
        }

        let si_ret = parse_side_info(s, frame_ptr.add(data_start), side_info_size);
        if si_ret < 0 {
            return si_ret;
        }

        let frame_data_start = data_start + side_info_size;
        let frame_data_len = if frame_len > frame_data_start {
            frame_len - frame_data_start
        } else {
            0
        };
        accumulate_main_data(s, frame_ptr.add(frame_data_start), frame_data_len);

        let keep = s.si_main_data_begin as usize;
        let main_data_start = if keep + frame_data_len <= s.main_data_len as usize {
            s.main_data_len as usize - keep - frame_data_len
        } else {
            0
        };
        s.main_data_bit_pos = (main_data_start * 8) as u16;

        let num_channels = s.channels as usize;
        let num_granules: usize = if lsf { 1 } else { 2 };
        let ms_stereo = num_channels == 2 && s.channel_mode == 1 && (s.mode_extension & 0x02) != 0;
        let i_stereo = num_channels == 2 && s.channel_mode == 1 && (s.mode_extension & 0x01) != 0;

        let mut gr: usize = 0;
        while gr < num_granules {
            let mut ch: usize = 0;
            while ch < num_channels {
                let ret = decode_granule_channel(s, gr, ch, ms_stereo);
                if ret < 0 {
                    return ret;
                }
                if probe_active(s.frame_count) {
                    let sys = &*s.syscalls;
                    let idx = gi_idx(gr, ch);
                    // side-info probe (compact)
                    probe_emit(
                        sys,
                        b"side",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"bt=",
                        *s.gi_block_type.as_ptr().add(idx) as i32,
                        core::ptr::null(),
                        0,
                    );
                    probe_emit(
                        sys,
                        b"side2",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"big=",
                        *s.gi_big_values.as_ptr().add(idx) as i32,
                        core::ptr::null(),
                        0,
                    );
                    probe_emit(
                        sys,
                        b"side3",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"gg=",
                        *s.gi_global_gain.as_ptr().add(idx) as i32,
                        core::ptr::null(),
                        0,
                    );
                    probe_emit(
                        sys,
                        b"side4",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"p23=",
                        *s.gi_part2_3_length.as_ptr().add(idx) as i32,
                        core::ptr::null(),
                        0,
                    );
                    let fl_probe = s.freq_lines.as_ptr().add(ch * GRANULE_SAMPLES);
                    probe_emit(
                        sys,
                        b"reqz",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"",
                        0,
                        fl_probe,
                        16,
                    );
                }
                ch += 1;
            }

            // Joint stereo. `huff_values` still holds the right channel's
            // quantised lines, which say where its intensity region starts.
            if i_stereo {
                let idx_r = gi_idx(gr, 1);
                process_intensity_stereo(
                    s.freq_lines.as_mut_ptr(),
                    s.huff_values.as_ptr(),
                    s.scalefactors.as_ptr().add(sf_idx(gr, 1, 0)),
                    s.is_slen.as_ptr(),
                    *s.gi_block_type.as_ptr().add(idx_r),
                    *s.gi_mixed_block.as_ptr().add(idx_r) != 0,
                    s.sample_rate,
                    ms_stereo,
                    if lsf {
                        Some((*s.gi_scalefac_compress.as_ptr().add(idx_r) & 1) as u32)
                    } else {
                        None
                    },
                );
            } else if ms_stereo {
                process_ms_stereo(s.freq_lines.as_mut_ptr());
            }

            // Antialias + reorder + IMDCT + change_sign per channel
            ch = 0;
            while ch < num_channels {
                let idx = gi_idx(gr, ch);
                let bt = *s.gi_block_type.as_ptr().add(idx);
                let mb = *s.gi_mixed_block.as_ptr().add(idx) != 0;

                let fl = s.freq_lines.as_mut_ptr().add(ch * GRANULE_SAMPLES);

                if probe_active(s.frame_count) {
                    let sys = &*s.syscalls;
                    probe_emit(
                        sys,
                        b"reqms",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"",
                        0,
                        fl,
                        16,
                    );
                }

                // n_long_bands: subbands at granule start that use LONG-block
                // IMDCT (matching minimp3 L3_decode). Only mixed short blocks
                // need this > 0; everything else (pure long/start/stop/short)
                // lets process_imdct's else-branch handle all 32 subbands with
                // the appropriate window. Treating bt != 2 as "n_long_bands=32"
                // would wrongly force LONG window for STOP blocks.
                let n_long_bands: usize = if bt == 2 && mb {
                    // The long part ends at line 36 (2 subbands), or 72 at
                    // 8 kHz (4).
                    *get_sfb_table(s.sample_rate).add(mixed_long_sfbs(lsf)) / 18
                } else {
                    0
                };

                // Antialias (matches minimp3): default 31 seams for long-like
                // blocks; for short/mixed blocks limit to n_long_bands - 1 so
                // we never butterfly across the long→short seam.
                let aa_bands = if bt == 2 {
                    if n_long_bands == 0 {
                        0
                    } else {
                        n_long_bands - 1
                    }
                } else {
                    31
                };
                if aa_bands > 0 {
                    antialias_butterflies(fl, aa_bands);
                }

                // Reorder short-block portion (window-interleave).
                if bt == 2 {
                    // A mixed block's short part starts at short band 3.
                    let widths_ptr =
                        get_sfb_short_widths(s.sample_rate).add(if mb { 3 } else { 0 });
                    let scratch = s.huff_values.as_mut_ptr();
                    let short_start = fl.add(n_long_bands * 18);
                    let nbands_short = 32 - n_long_bands;
                    reorder_short(short_start, scratch, widths_ptr, nbands_short);
                }

                if probe_active(s.frame_count) {
                    let sys = &*s.syscalls;
                    probe_emit(
                        sys,
                        b"aaaz",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"",
                        0,
                        fl,
                        16,
                    );
                    // Also dump samples from band 1 (post-antialias seams visible here)
                    probe_emit(
                        sys,
                        b"aaaz1",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"",
                        0,
                        fl.add(18),
                        16,
                    );
                }

                // IMDCT (handles long+short split internally based on n_long_bands).
                process_imdct(fl, s.overlap.as_mut_ptr().add(ch * 576), bt, n_long_bands);

                // L3_change_sign: required for polyphase synthesis.
                l3_change_sign(fl);

                if probe_active(s.frame_count) {
                    let sys = &*s.syscalls;
                    probe_emit(
                        sys,
                        b"imdct",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"",
                        0,
                        fl,
                        16,
                    );
                    // Band 1 region — exposes change_sign flips
                    probe_emit(
                        sys,
                        b"imdct1",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"",
                        0,
                        fl.add(18),
                        16,
                    );
                    // Band 11 region — exposes deeper synthesis state
                    probe_emit(
                        sys,
                        b"imdct11",
                        s.frame_count,
                        gr as u8,
                        ch as u8,
                        b"",
                        0,
                        fl.add(198),
                        16,
                    );
                }

                ch += 1;
            }

            // Synthesis: emits 18 polyphase output blocks × 32 samples × nch.
            let output_offset = gr * GRANULE_SAMPLES * num_channels;
            mp3d_synth_granule(
                s.qmf_state.as_mut_ptr(),
                s.freq_lines.as_mut_ptr(),
                18,
                num_channels,
                s.out_buf.as_mut_ptr().add(output_offset),
                s.lins.as_mut_ptr(),
            );

            if probe_active(s.frame_count) {
                let sys = &*s.syscalls;
                // Dump PCM samples at 3 strategic offsets in this granule.
                let mut pcm_buf = [0u8; 256];
                let bp = pcm_buf.as_mut_ptr();
                let nch = num_channels;
                let emit_at =
                    |bp: *mut u8, label: &[u8], gr_val: usize, sample_off: usize| -> usize {
                        let mut p = 0usize;
                        let mut t = 0;
                        while t < label.len() && p < 6 {
                            *bp.add(p) = label[t];
                            p += 1;
                            t += 1;
                        }
                        while p < 6 {
                            *bp.add(p) = b' ';
                            p += 1;
                        }
                        *bp.add(p) = b' ';
                        p += 1;
                        *bp.add(p) = b'f';
                        p += 1;
                        p += fmt_u32_raw(bp.add(p), s.frame_count);
                        *bp.add(p) = b' ';
                        p += 1;
                        *bp.add(p) = b'g';
                        p += 1;
                        p += fmt_u32_raw(bp.add(p), gr_val as u32);
                        let mut k = 0;
                        while k < 16 {
                            *bp.add(p) = b' ';
                            p += 1;
                            let sample = *s
                                .out_buf
                                .as_ptr()
                                .add(output_offset + (sample_off + k) * nch);
                            p += fmt_i16_raw(bp.add(p), sample);
                            k += 1;
                        }
                        p
                    };

                // sample 0 (head of granule)
                let p = emit_at(bp, b"pcmL", gr, 0);
                dev_log(sys, 3, bp, p);
                // sample 248 (middle of granule)
                let p = emit_at(bp, b"pcm248", gr, 248);
                dev_log(sys, 3, bp, p);
                // sample 448 (where bin diverges from minimp3 at frame 0)
                let p = emit_at(bp, b"pcm448", gr, 448);
                dev_log(sys, 3, bp, p);
                // sample 560 (near end of granule)
                let p = emit_at(bp, b"pcm560", gr, 560);
                dev_log(sys, 3, bp, p);
            }

            gr += 1;
        }

        // Mono → stereo expansion (interleave)
        let samples = num_granules * GRANULE_SAMPLES;
        if num_channels == 1 {
            let mut i: usize = samples;
            while i > 0 {
                i -= 1;
                let mono = *s.out_buf.as_ptr().add(i);
                let st_idx = i * 2;
                *s.out_buf.as_mut_ptr().add(st_idx) = mono;
                *s.out_buf.as_mut_ptr().add(st_idx + 1) = mono;
            }
        }

        (samples * 2) as i32
    }
}

fn parse_side_info(s: &mut Mp3State, data: *const u8, len: usize) -> i32 {
    unsafe {
        let mut reader = br_new(data, len);
        let num_channels = s.channels as usize;

        let lsf = s.lsf != 0;
        // ISO 13818-3 §2.4.1.7: LSF side information has an 8-bit
        // main_data_begin, 1 or 2 private bits, no scfsi, one granule, a
        // 9-bit scalefac_compress and no preflag (it follows from
        // scalefac_compress).
        let mdb = br_read_bits(&mut reader, if lsf { 8 } else { 9 });
        if mdb < 0 {
            return -6;
        }
        s.si_main_data_begin = mdb as u16;

        if lsf {
            let pb = br_read_bits(&mut reader, num_channels as u8);
            if pb < 0 {
                return -6;
            }
            s.si_private_bits = pb as u8;
        } else if num_channels == 1 {
            let pb = br_read_bits(&mut reader, 5);
            if pb < 0 {
                return -6;
            }
            s.si_private_bits = pb as u8;
        } else {
            let pb = br_read_bits(&mut reader, 3);
            if pb < 0 {
                return -6;
            }
            s.si_private_bits = pb as u8;
        }

        let mut ch: usize = 0;
        while ch < num_channels && !lsf {
            let mut band: usize = 0;
            while band < 4 {
                let bit = br_read_bit(&mut reader);
                if bit < 0 {
                    return -6;
                }
                *s.si_scfsi.as_mut_ptr().add(ch * 4 + band) = bit as u8;
                band += 1;
            }
            ch += 1;
        }

        let num_granules: usize = if lsf { 1 } else { 2 };
        let mut gr: usize = 0;
        while gr < num_granules {
            ch = 0;
            while ch < num_channels {
                let idx = gi_idx(gr, ch);

                let v = br_read_bits(&mut reader, 12);
                if v < 0 {
                    return -6;
                }
                *s.gi_part2_3_length.as_mut_ptr().add(idx) = v as u16;

                let v = br_read_bits(&mut reader, 9);
                if v < 0 {
                    return -6;
                }
                *s.gi_big_values.as_mut_ptr().add(idx) = v as u16;

                let v = br_read_bits(&mut reader, 8);
                if v < 0 {
                    return -6;
                }
                *s.gi_global_gain.as_mut_ptr().add(idx) = v as u8;

                let v = br_read_bits(&mut reader, if lsf { 9 } else { 4 });
                if v < 0 {
                    return -6;
                }
                *s.gi_scalefac_compress.as_mut_ptr().add(idx) = v as u16;

                let v = br_read_bit(&mut reader);
                if v < 0 {
                    return -6;
                }
                *s.gi_window_switching.as_mut_ptr().add(idx) = v as u8;

                if v != 0 {
                    let bt = br_read_bits(&mut reader, 2);
                    if bt < 0 {
                        return -6;
                    }
                    *s.gi_block_type.as_mut_ptr().add(idx) = bt as u8;

                    let mb = br_read_bit(&mut reader);
                    if mb < 0 {
                        return -6;
                    }
                    *s.gi_mixed_block.as_mut_ptr().add(idx) = mb as u8;

                    let ts0 = br_read_bits(&mut reader, 5);
                    if ts0 < 0 {
                        return -6;
                    }
                    *s.gi_table_select.as_mut_ptr().add(idx * 3) = ts0 as u8;
                    let ts1 = br_read_bits(&mut reader, 5);
                    if ts1 < 0 {
                        return -6;
                    }
                    *s.gi_table_select.as_mut_ptr().add(idx * 3 + 1) = ts1 as u8;
                    *s.gi_table_select.as_mut_ptr().add(idx * 3 + 2) = 0;

                    let sg0 = br_read_bits(&mut reader, 3);
                    if sg0 < 0 {
                        return -6;
                    }
                    *s.gi_subblock_gain.as_mut_ptr().add(idx * 3) = sg0 as u8;
                    let sg1 = br_read_bits(&mut reader, 3);
                    if sg1 < 0 {
                        return -6;
                    }
                    *s.gi_subblock_gain.as_mut_ptr().add(idx * 3 + 1) = sg1 as u8;
                    let sg2 = br_read_bits(&mut reader, 3);
                    if sg2 < 0 {
                        return -6;
                    }
                    *s.gi_subblock_gain.as_mut_ptr().add(idx * 3 + 2) = sg2 as u8;

                    if bt as u8 == 2 && mb == 0 {
                        *s.gi_region0_count.as_mut_ptr().add(idx) = 8;
                    } else {
                        *s.gi_region0_count.as_mut_ptr().add(idx) = 7;
                    }
                    *s.gi_region1_count.as_mut_ptr().add(idx) = 36;
                } else {
                    *s.gi_block_type.as_mut_ptr().add(idx) = 0;
                    *s.gi_mixed_block.as_mut_ptr().add(idx) = 0;

                    let ts0 = br_read_bits(&mut reader, 5);
                    if ts0 < 0 {
                        return -6;
                    }
                    *s.gi_table_select.as_mut_ptr().add(idx * 3) = ts0 as u8;
                    let ts1 = br_read_bits(&mut reader, 5);
                    if ts1 < 0 {
                        return -6;
                    }
                    *s.gi_table_select.as_mut_ptr().add(idx * 3 + 1) = ts1 as u8;
                    let ts2 = br_read_bits(&mut reader, 5);
                    if ts2 < 0 {
                        return -6;
                    }
                    *s.gi_table_select.as_mut_ptr().add(idx * 3 + 2) = ts2 as u8;

                    let r0 = br_read_bits(&mut reader, 4);
                    if r0 < 0 {
                        return -6;
                    }
                    *s.gi_region0_count.as_mut_ptr().add(idx) = r0 as u8;
                    let r1 = br_read_bits(&mut reader, 3);
                    if r1 < 0 {
                        return -6;
                    }
                    *s.gi_region1_count.as_mut_ptr().add(idx) = r1 as u8;
                }

                // LSF: decode_scalefactors sets preflag from scalefac_compress.
                let pf = if lsf { 0 } else { br_read_bit(&mut reader) };
                if pf < 0 {
                    return -6;
                }
                *s.gi_preflag.as_mut_ptr().add(idx) = pf as u8;
                let ss = br_read_bit(&mut reader);
                if ss < 0 {
                    return -6;
                }
                *s.gi_scalefac_scale.as_mut_ptr().add(idx) = ss as u8;
                let ct = br_read_bit(&mut reader);
                if ct < 0 {
                    return -6;
                }
                *s.gi_count1table_select.as_mut_ptr().add(idx) = ct as u8;

                ch += 1;
            }
            gr += 1;
        }

        0
    }
}

fn accumulate_main_data(s: &mut Mp3State, frame_data: *const u8, frame_data_len: usize) {
    unsafe {
        let keep = s.si_main_data_begin as usize;
        let reservoir_avail = s.reservoir_len as usize;
        let reservoir_use = if keep <= reservoir_avail {
            keep
        } else {
            reservoir_avail
        };

        if reservoir_use > 0 {
            let src_start = reservoir_avail - reservoir_use;
            let mut i: usize = 0;
            while i < reservoir_use {
                *s.main_data.as_mut_ptr().add(i) = *s.reservoir.as_ptr().add(src_start + i);
                i += 1;
            }
        }
        s.main_data_len = reservoir_use as u16;

        let space = 2048 - s.main_data_len as usize;
        let copy_len = if frame_data_len < space {
            frame_data_len
        } else {
            space
        };
        let dst_offset = s.main_data_len as usize;
        let mut i: usize = 0;
        while i < copy_len {
            *s.main_data.as_mut_ptr().add(dst_offset + i) = *frame_data.add(i);
            i += 1;
        }
        s.main_data_len += copy_len as u16;

        let total = s.main_data_len as usize;
        let save_len = if total < 512 { total } else { 512 };
        let save_start = total - save_len;
        i = 0;
        while i < save_len {
            *s.reservoir.as_mut_ptr().add(i) = *s.main_data.as_ptr().add(save_start + i);
            i += 1;
        }
        s.reservoir_len = save_len as u16;
    }
}

fn decode_granule_channel(s: &mut Mp3State, gr: usize, ch: usize, ms_stereo: bool) -> i32 {
    unsafe {
        let idx = gi_idx(gr, ch);

        let byte_start = s.main_data_bit_pos as usize / 8;
        let bit_offset = s.main_data_bit_pos as usize - byte_start * 8;

        let data_len = s.main_data_len as usize;
        if byte_start >= data_len {
            return -6;
        }

        let scalefac_bits = decode_scalefactors(s, gr, ch, byte_start, bit_offset);
        if scalefac_bits < 0 {
            return scalefac_bits;
        }

        {
            let reader_start = byte_start;
            let total_skip = bit_offset + scalefac_bits as usize;
            let mut reader = br_new(
                s.main_data.as_ptr().add(reader_start),
                data_len - reader_start,
            );
            if total_skip > 0 {
                let ret = br_skip_bits(&mut reader, total_skip);
                if ret < 0 {
                    return -6;
                }
            }

            let part2_3_len = *s.gi_part2_3_length.as_ptr().add(idx);
            let huff_bits = if part2_3_len > scalefac_bits as u16 {
                part2_3_len - scalefac_bits as u16
            } else {
                0
            };

            let ret = decode_spectral_data(
                &mut reader,
                *s.gi_big_values.as_ptr().add(idx),
                s.gi_table_select.as_ptr().add(idx * 3),
                *s.gi_region0_count.as_ptr().add(idx),
                *s.gi_region1_count.as_ptr().add(idx),
                *s.gi_count1table_select.as_ptr().add(idx) != 0,
                huff_bits,
                s.huff_values.as_mut_ptr(),
                *s.gi_block_type.as_ptr().add(idx),
                s.sample_rate,
            );
            if ret < 0 {
                return ret;
            }
        }

        requantize(
            s.huff_values.as_ptr(),
            s.freq_lines.as_mut_ptr().add(ch * GRANULE_SAMPLES),
            s.scalefactors.as_ptr().add(sf_idx(gr, ch, 0)),
            *s.gi_global_gain.as_ptr().add(idx),
            *s.gi_scalefac_scale.as_ptr().add(idx) != 0,
            *s.gi_block_type.as_ptr().add(idx),
            *s.gi_mixed_block.as_ptr().add(idx) != 0,
            s.gi_subblock_gain.as_ptr().add(idx * 3),
            *s.gi_preflag.as_ptr().add(idx) != 0,
            s.sample_rate,
            ms_stereo,
            s.lsf != 0,
        );

        s.main_data_bit_pos += *s.gi_part2_3_length.as_ptr().add(idx);
        0
    }
}

fn decode_scalefactors(
    s: &mut Mp3State,
    gr: usize,
    ch: usize,
    byte_start: usize,
    bit_offset: usize,
) -> i32 {
    unsafe {
        let idx = gi_idx(gr, ch);
        let data_len = s.main_data_len as usize;

        let mut reader = br_new(s.main_data.as_ptr().add(byte_start), data_len - byte_start);
        if bit_offset > 0 {
            let ret = br_skip_bits(&mut reader, bit_offset);
            if ret < 0 {
                return -6;
            }
        }

        if s.lsf != 0 {
            return decode_scalefactors_lsf(s, gr, ch, &mut reader);
        }

        let sfc = *s.gi_scalefac_compress.as_ptr().add(idx) as usize;
        let sfc_safe = if sfc > 15 { 15 } else { sfc };
        let (slen1, slen2) = *SLEN_TABLE.as_ptr().add(sfc_safe);
        let mut bits_read: usize = 0;

        let block_type = *s.gi_block_type.as_ptr().add(idx);
        let mixed = *s.gi_mixed_block.as_ptr().add(idx) != 0;
        let sf_base = sf_idx(gr, ch, 0);

        // Zero the destination range first so unused slots are deterministic 0.
        let mut z: usize = 0;
        while z < 39 {
            *s.scalefactors.as_mut_ptr().add(sf_base + z) = 0;
            z += 1;
        }

        if block_type == 2 {
            if mixed {
                // 44.1/48 kHz mixed: 8 long bands [0..7] + short bands sfb=3..11 × 3 wins
                let mut band: usize = 0;
                while band < 8 {
                    if slen1 > 0 {
                        let v = br_read_bits(&mut reader, slen1);
                        if v < 0 {
                            return -6;
                        }
                        *s.scalefactors.as_mut_ptr().add(sf_base + band) = v as u8;
                        bits_read += slen1 as usize;
                    }
                    band += 1;
                }
                // Short bands sfb=3..5 (slen1)
                let mut sfb: usize = 3;
                while sfb < 6 {
                    let mut win: usize = 0;
                    while win < 3 {
                        let band_idx = 8 + (sfb - 3) * 3 + win;
                        if slen1 > 0 {
                            let v = br_read_bits(&mut reader, slen1);
                            if v < 0 {
                                return -6;
                            }
                            *s.scalefactors.as_mut_ptr().add(sf_base + band_idx) = v as u8;
                            bits_read += slen1 as usize;
                        }
                        win += 1;
                    }
                    sfb += 1;
                }
                // Short bands sfb=6..11 (slen2)
                sfb = 6;
                while sfb < 12 {
                    let mut win: usize = 0;
                    while win < 3 {
                        let band_idx = 8 + (sfb - 3) * 3 + win;
                        if slen2 > 0 {
                            let v = br_read_bits(&mut reader, slen2);
                            if v < 0 {
                                return -6;
                            }
                            *s.scalefactors.as_mut_ptr().add(sf_base + band_idx) = v as u8;
                            bits_read += slen2 as usize;
                        }
                        win += 1;
                    }
                    sfb += 1;
                }
            } else {
                // Pure short: 12 SFBs × 3 wins
                let mut sfb: usize = 0;
                while sfb < 6 {
                    let mut win: usize = 0;
                    while win < 3 {
                        let band_idx = sfb * 3 + win;
                        if slen1 > 0 {
                            let v = br_read_bits(&mut reader, slen1);
                            if v < 0 {
                                return -6;
                            }
                            *s.scalefactors.as_mut_ptr().add(sf_base + band_idx) = v as u8;
                            bits_read += slen1 as usize;
                        }
                        win += 1;
                    }
                    sfb += 1;
                }
                sfb = 6;
                while sfb < 12 {
                    let mut win: usize = 0;
                    while win < 3 {
                        let band_idx = sfb * 3 + win;
                        if slen2 > 0 {
                            let v = br_read_bits(&mut reader, slen2);
                            if v < 0 {
                                return -6;
                            }
                            *s.scalefactors.as_mut_ptr().add(sf_base + band_idx) = v as u8;
                            bits_read += slen2 as usize;
                        }
                        win += 1;
                    }
                    sfb += 1;
                }
            }
        } else {
            // Long block: 22 SFBs in 4 groups, with SCFSI reuse for gr=1.
            let group_starts: [usize; 4] = [0, 6, 11, 16];
            let group_ends: [usize; 4] = [6, 11, 16, 21];

            let mut group_idx: usize = 0;
            while group_idx < 4 {
                let start = *group_starts.as_ptr().add(group_idx);
                let end = *group_ends.as_ptr().add(group_idx);
                let reuse = gr == 1 && *s.si_scfsi.as_ptr().add(ch * 4 + group_idx) != 0;
                let slen = if group_idx < 2 { slen1 } else { slen2 };

                let mut sfb = start;
                while sfb < end {
                    if reuse {
                        let prev_base = sf_idx(0, ch, 0);
                        *s.scalefactors.as_mut_ptr().add(sf_base + sfb) =
                            *s.scalefactors.as_ptr().add(prev_base + sfb);
                    } else if slen > 0 {
                        let v = br_read_bits(&mut reader, slen);
                        if v < 0 {
                            return -6;
                        }
                        *s.scalefactors.as_mut_ptr().add(sf_base + sfb) = v as u8;
                        bits_read += slen as usize;
                    }
                    sfb += 1;
                }
                group_idx += 1;
            }
        }

        bits_read as i32
    }
}

/// LSF scalefactors (ISO 13818-3 §2.4.3.2): scalefac_compress selects four
/// slen values and a row of `NR_OF_SFB`; the scalefactors are read in slot
/// order, partition by partition, each with its partition's slen (none when
/// it is 0). The right channel of an intensity-stereo frame reads
/// scalefac_compress / 2 against the second three rows, and its slen per
/// slot is kept for the illegal-position test. Returns the bits read.
fn decode_scalefactors_lsf(s: &mut Mp3State, gr: usize, ch: usize, reader: &mut BitReader) -> i32 {
    unsafe {
        let idx = gi_idx(gr, ch);
        let sfc = *s.gi_scalefac_compress.as_ptr().add(idx) as u32;
        let block_type = *s.gi_block_type.as_ptr().add(idx);
        let mixed = *s.gi_mixed_block.as_ptr().add(idx) != 0;
        let is_right = ch == 1 && s.channel_mode == 1 && (s.mode_extension & 0x01) != 0;

        let mut slen = [0u8; 4];
        let row: usize;
        let mut preflag = 0u8;
        if is_right {
            let isc = sfc >> 1;
            if isc < 180 {
                slen[0] = (isc / 36) as u8;
                slen[1] = ((isc % 36) / 6) as u8;
                slen[2] = ((isc % 36) % 6) as u8;
                row = 3;
            } else if isc < 244 {
                let v = isc - 180;
                slen[0] = ((v & 63) >> 4) as u8;
                slen[1] = ((v & 15) >> 2) as u8;
                slen[2] = (v & 3) as u8;
                row = 4;
            } else {
                let v = isc - 244;
                slen[0] = (v / 3) as u8;
                slen[1] = (v % 3) as u8;
                row = 5;
            }
        } else if sfc < 400 {
            slen[0] = ((sfc >> 4) / 5) as u8;
            slen[1] = ((sfc >> 4) % 5) as u8;
            slen[2] = ((sfc & 15) >> 2) as u8;
            slen[3] = (sfc & 3) as u8;
            row = 0;
        } else if sfc < 500 {
            let v = sfc - 400;
            slen[0] = ((v >> 2) / 5) as u8;
            slen[1] = ((v >> 2) % 5) as u8;
            slen[2] = (v & 3) as u8;
            row = 1;
        } else {
            let v = sfc - 500;
            slen[0] = (v / 3) as u8;
            slen[1] = (v % 3) as u8;
            preflag = 1;
            row = 2;
        }
        *s.gi_preflag.as_mut_ptr().add(idx) = preflag;

        let column = if block_type == 2 {
            if mixed {
                2
            } else {
                1
            }
        } else {
            0
        };
        let counts = NR_OF_SFB.as_ptr().add(row);
        let counts = (*counts).as_ptr().add(column);

        let sf_base = sf_idx(gr, ch, 0);
        let mut z: usize = 0;
        while z < 39 {
            *s.scalefactors.as_mut_ptr().add(sf_base + z) = 0;
            if is_right {
                *s.is_slen.as_mut_ptr().add(z) = 0;
            }
            z += 1;
        }

        let mut slot: usize = 0;
        let mut bits_read: usize = 0;
        let mut part: usize = 0;
        while part < 4 {
            let n = (*counts)[part] as usize;
            let bits = slen[part];
            let mut i: usize = 0;
            while i < n && slot < 39 {
                if bits > 0 {
                    let v = br_read_bits(reader, bits);
                    if v < 0 {
                        return -6;
                    }
                    *s.scalefactors.as_mut_ptr().add(sf_base + slot) = v as u8;
                    bits_read += bits as usize;
                }
                if is_right {
                    *s.is_slen.as_mut_ptr().add(slot) = bits;
                }
                slot += 1;
                i += 1;
            }
            part += 1;
        }
        bits_read as i32
    }
}

// ============================================================================
// Section 15: Codec API
// ============================================================================

/// The fields a step moves when it does work; the root steps the decoder
/// again while the mark changes.
pub fn mp3_wake_mark(s: &Mp3State) -> u32 {
    let mut m = s.phase as u32;
    for v in [
        s.id3_skip,
        u32::from(s.io_off),
        u32::from(s.io_len),
        s.frame_pos as u32,
        s.frame_size as u32,
        u32::from(s.out_pos),
        u32::from(s.out_len),
        s.last_sent_rate,
        s.frame_count,
    ] {
        m = super::super::wake_mix(m, v);
    }
    m
}

pub unsafe fn mp3_init(
    s: &mut Mp3State,
    syscalls: *const SyscallTable,
    input: super::input::Input,
    out_chan: i32,
) {
    s.syscalls = syscalls;
    s.input = input;
    s.out_chan = out_chan;
    s.pending_out = 0;
    s.pending_offset = 0;
    s.frame_pos = 0;
    s.frame_size = 0;
    s.sample_rate = 44100;
    s.channels = 2;
    s.channel_mode = 0;
    s.mode_extension = 0;
    s.has_crc = 0;
    s.lsf = 0;
    s.phase = Mp3Phase::Sync;
    s.id3_skip = 0;
    s.io_off = 0;
    s.io_len = 0;
    s.out_pos = 0;
    s.out_len = 0;
    s.frame_count = 0;
    s.main_data_len = 0;
    s.main_data_bit_pos = 0;
    s.reservoir_len = 0;
    s.last_sent_rate = 0;
    s.underrun_count = 0;

    let mut i: usize = 0;
    while i < 960 {
        *s.qmf_state.as_mut_ptr().add(i) = 0;
        i += 1;
    }
    i = 0;
    while i < 1152 {
        *s.overlap.as_mut_ptr().add(i) = 0;
        i += 1;
    }
    i = 0;
    while i < 2112 {
        *s.lins.as_mut_ptr().add(i) = 0;
        i += 1;
    }
    i = 0;
    while i < 1152 {
        *s.freq_lines.as_mut_ptr().add(i) = 0;
        i += 1;
    }

    let sys = &*s.syscalls;
    dev_log(sys, 3, b"[mp3] init".as_ptr(), 10);
}

pub unsafe fn mp3_feed_detect(s: &mut Mp3State, buf: *const u8, len: usize) {
    s.frame_pos = 0;
    s.id3_skip = 0;

    if len >= 3 && *buf == b'I' && *buf.add(1) == b'D' && *buf.add(2) == b'3' {
        if len >= 10 {
            let s6 = *buf.add(6) as u32;
            let s7 = *buf.add(7) as u32;
            let s8 = *buf.add(8) as u32;
            let s9 = *buf.add(9) as u32;
            let tag_body_size = (s6 << 21) | (s7 << 14) | (s8 << 7) | s9;
            let total_tag_size = 10 + tag_body_size;
            if total_tag_size > len as u32 {
                s.id3_skip = total_tag_size - len as u32;
            }
        }
        return;
    }

    if len >= 4 && *buf == 0xFF && (*buf.add(1) & 0xE0) == 0xE0 {
        let mut sr: u32 = 0;
        let mut ch: u8 = 0;
        let mut cm: u8 = 0;
        let mut me: u8 = 0;
        let mut hc: u8 = 0;
        let mut fs: usize = 0;
        let mut lsf: u8 = 0;
        let ret = parse_header(
            buf, &mut sr, &mut ch, &mut cm, &mut me, &mut hc, &mut fs, &mut lsf,
        );
        if ret == 0 && fs > 0 && fs <= 1500 {
            s.sample_rate = sr;
            s.channels = ch;
            s.channel_mode = cm;
            s.mode_extension = me;
            s.has_crc = hc;
            s.lsf = lsf;
            s.frame_size = fs;
            let copy_len = if len > fs { fs } else { len };
            let mut j: usize = 0;
            while j < copy_len {
                *s.frame_buf.as_mut_ptr().add(j) = *buf.add(j);
                j += 1;
            }
            s.frame_pos = copy_len;
            if s.frame_pos >= s.frame_size {
                s.phase = Mp3Phase::Decode;
            } else {
                s.phase = Mp3Phase::Frame;
            }
        }
    }
}

pub unsafe fn mp3_step(s: &mut Mp3State) -> StepReturn {
    if s.syscalls.is_null() {
        return StepReturn::error(-1);
    }
    let sys = &*s.syscalls;
    let input = s.input;
    let out_chan = s.out_chan;

    if s.out_pos < s.out_len && s.sample_rate != s.last_sent_rate && s.sample_rate > 0 {
        // The PCM in `out_buf` follows the format record that states its
        // rate; the record goes first, whole, or the PCM waits.
        let rec = format::encode(s.sample_rate);
        if (sys.channel_write)(out_chan, rec.as_ptr(), format::LEN) == format::LEN as i32 {
            s.last_sent_rate = s.sample_rate;
        }
    }

    if s.out_pos < s.out_len && (s.sample_rate == s.last_sent_rate || s.sample_rate == 0) {
        let out_poll = (sys.channel_poll)(out_chan, POLL_OUT);
        if out_poll > 0 && ((out_poll as u32) & POLL_OUT) != 0 {
            let remaining_bytes = ((s.out_len - s.out_pos) as usize) * 2;
            let chunk = if remaining_bytes > 2048 {
                2048
            } else {
                remaining_bytes
            };
            let src = s.out_buf.as_ptr().add(s.out_pos as usize) as *const u8;
            let written = (sys.channel_write)(out_chan, src, chunk);
            if written > 0 {
                s.out_pos += (written as usize / 2) as u16;
            }
        }
    }

    if s.id3_skip > 0 {
        let in_poll = input.poll(sys, POLL_IN);
        if in_poll <= 0 || ((in_poll as u32) & POLL_IN) == 0 {
            return StepReturn::Continue;
        }
        let max_read = if s.id3_skip > IO_BUF_SIZE as u32 {
            IO_BUF_SIZE
        } else {
            s.id3_skip as usize
        };
        let read = input.read(sys, s.io_buf.as_mut_ptr(), max_read);
        if read > 0 {
            s.id3_skip -= read as u32;
        }
        return StepReturn::Continue;
    }

    if s.phase == Mp3Phase::Sync {
        // Scan what is carried from the last read; read more only when fewer
        // than a header's bytes are left, keeping them at the front.
        if s.io_len - s.io_off < 4 {
            let keep = (s.io_len - s.io_off) as usize;
            let off = s.io_off as usize;
            let mut k = 0;
            while k < keep {
                *s.io_buf.as_mut_ptr().add(k) = *s.io_buf.as_ptr().add(off + k);
                k += 1;
            }
            s.io_off = 0;
            s.io_len = keep as u16;
            let in_poll = input.poll(sys, POLL_IN);
            if in_poll <= 0 || ((in_poll as u32) & POLL_IN) == 0 {
                return StepReturn::Continue;
            }
            let read = input.read(sys, s.io_buf.as_mut_ptr().add(keep), IO_BUF_SIZE - keep);
            if read <= 0 {
                return StepReturn::Continue;
            }
            s.io_len += read as u16;
        }

        let count = s.io_len as usize;
        let mut pos: usize = s.io_off as usize;
        while pos + 3 < count {
            let b0 = *s.io_buf.as_ptr().add(pos);
            let b1 = *s.io_buf.as_ptr().add(pos + 1);
            if b0 == 0xFF && (b1 & 0xE0) == 0xE0 {
                let mut sr: u32 = 0;
                let mut ch: u8 = 0;
                let mut cm: u8 = 0;
                let mut me: u8 = 0;
                let mut hc: u8 = 0;
                let mut fs: usize = 0;
                let mut lsf: u8 = 0;
                let ret = parse_header(
                    s.io_buf.as_ptr().add(pos),
                    &mut sr,
                    &mut ch,
                    &mut cm,
                    &mut me,
                    &mut hc,
                    &mut fs,
                    &mut lsf,
                );
                if ret == 0 && fs > 0 && fs <= 1500 {
                    s.sample_rate = sr;
                    s.channels = ch;
                    s.channel_mode = cm;
                    s.mode_extension = me;
                    s.has_crc = hc;
                    s.lsf = lsf;
                    s.frame_size = fs;

                    let avail = count - pos;
                    let copy_len = if avail > fs { fs } else { avail };
                    let mut j: usize = 0;
                    while j < copy_len {
                        *s.frame_buf.as_mut_ptr().add(j) = *s.io_buf.as_ptr().add(pos + j);
                        j += 1;
                    }
                    s.frame_pos = copy_len;
                    s.io_off = (pos + copy_len) as u16;

                    if s.frame_pos >= s.frame_size {
                        s.phase = Mp3Phase::Decode;
                    } else {
                        s.phase = Mp3Phase::Frame;
                    }
                    return StepReturn::Continue;
                }
            }
            pos += 1;
        }
        // No header: keep the last bytes, which may start one.
        s.io_off = pos as u16;
        return StepReturn::Continue;
    }

    if s.phase == Mp3Phase::Frame {
        let in_poll = input.poll(sys, POLL_IN);
        if in_poll <= 0 || ((in_poll as u32) & POLL_IN) == 0 {
            if s.out_pos >= s.out_len {
                s.underrun_count += 1;
            }
            return StepReturn::Continue;
        }

        let needed = s.frame_size - s.frame_pos;
        if s.io_off < s.io_len {
            let n = needed.min((s.io_len - s.io_off) as usize);
            let off = s.io_off as usize;
            let mut j: usize = 0;
            while j < n {
                if s.frame_pos < 1500 {
                    *s.frame_buf.as_mut_ptr().add(s.frame_pos) = *s.io_buf.as_ptr().add(off + j);
                    s.frame_pos += 1;
                }
                j += 1;
            }
            s.io_off += n as u16;
            if s.frame_pos >= s.frame_size {
                s.phase = Mp3Phase::Decode;
            }
            return StepReturn::Continue;
        }
        s.io_off = 0;
        s.io_len = 0;
        let max_read = if needed > IO_BUF_SIZE {
            IO_BUF_SIZE
        } else {
            needed
        };
        let read = input.read(sys, s.io_buf.as_mut_ptr(), max_read);
        if read <= 0 {
            return StepReturn::Continue;
        }

        let count = read as usize;
        let mut j: usize = 0;
        while j < count {
            if s.frame_pos < 1500 {
                *s.frame_buf.as_mut_ptr().add(s.frame_pos) = *s.io_buf.as_ptr().add(j);
                s.frame_pos += 1;
            }
            j += 1;
        }

        if s.frame_pos >= s.frame_size {
            s.phase = Mp3Phase::Decode;
        }
        return StepReturn::Continue;
    }

    if s.phase == Mp3Phase::Decode && s.out_pos >= s.out_len {
        let result = decode_frame(s);
        if result >= 0 {
            s.out_pos = 0;
            s.out_len = result as u16;
            s.frame_count = s.frame_count.wrapping_add(1);

            if s.frame_count & 63 == 0 && s.underrun_count > 0 {
                let mut lb = [0u8; 48];
                let bp = lb.as_mut_ptr();
                let tag = b"[mp3] underrun f=";
                let mut p = 0usize;
                let mut t = 0usize;
                while t < tag.len() {
                    *bp.add(p) = *tag.as_ptr().add(t);
                    p += 1;
                    t += 1;
                }
                p += fmt_u32_raw(bp.add(p), s.frame_count);
                let tag2 = b" n=";
                t = 0;
                while t < tag2.len() {
                    *bp.add(p) = *tag2.as_ptr().add(t);
                    p += 1;
                    t += 1;
                }
                p += fmt_u32_raw(bp.add(p), s.underrun_count);
                dev_log(sys, 2, bp, p);
                s.underrun_count = 0;
            }
        } else {
            let mut lb = [0u8; 48];
            let bp = lb.as_mut_ptr();
            let tag = b"[mp3] err ";
            let mut p = 0usize;
            let mut t = 0usize;
            while t < tag.len() {
                *bp.add(p) = *tag.as_ptr().add(t);
                p += 1;
                t += 1;
            }
            p += fmt_i16_raw(bp.add(p), result as i16);
            *bp.add(p) = b' ';
            p += 1;
            *bp.add(p) = b'B';
            p += 1;
            let mut bi = 0usize;
            while bi < 4 {
                *bp.add(p) = b',';
                p += 1;
                p += fmt_u32_raw(bp.add(p), *s.gi_big_values.as_ptr().add(bi) as u32);
                bi += 1;
            }
            *bp.add(p) = b' ';
            p += 1;
            *bp.add(p) = b'T';
            p += 1;
            bi = 0;
            while bi < 4 {
                *bp.add(p) = b',';
                p += 1;
                p += fmt_u32_raw(bp.add(p), *s.gi_table_select.as_ptr().add(bi * 3) as u32);
                bi += 1;
            }
            dev_log(sys, 1, bp, p);
        }
        s.frame_pos = 0;
        s.frame_size = 0;
        s.phase = Mp3Phase::Sync;
        return StepReturn::Burst;
    }

    StepReturn::Continue
}
