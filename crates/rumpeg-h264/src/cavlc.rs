//! CAVLC residual encode/decode (paired tables for round-trip fidelity).

#![allow(clippy::needless_range_loop)]

use crate::bitstream::{BitReader, BitWriter};
use crate::error::{Error, Result};
use crate::tables::{
    coeff_token_table, nc_category, run_before_table, total_zeros_table, CoeffTokenCode, ZIGZAG4,
};

/// Decode one residual block into zigzag-ordered levels (`max_coeff` is 16, 15, or 4).
pub fn cavlc_decode_block(
    r: &mut BitReader<'_>,
    n_c: i32,
    max_coeff: usize,
) -> Result<(usize, [i32; 16])> {
    let (total_coeff, trailing_ones) = read_coeff_token(r, n_c, max_coeff)?;
    let mut levels = [0i32; 16];
    if total_coeff == 0 {
        return Ok((0, levels));
    }

    let mut coeff_level = [0i32; 16];
    for i in 0..trailing_ones {
        let sign = r.read_bit()?;
        coeff_level[i] = if sign == 0 { 1 } else { -1 };
    }

    let mut suffix_length = if total_coeff > 10 && trailing_ones < 3 {
        1
    } else {
        0
    };
    for i in trailing_ones..total_coeff {
        let mut level = read_level(r, suffix_length)?;
        // First remaining level cannot be ±1 when TrailingOnes < 3.
        if i == trailing_ones && trailing_ones < 3 {
            level += if level > 0 { 1 } else { -1 };
        }
        coeff_level[i] = level;
        if suffix_length == 0 {
            suffix_length = 1;
        }
        if level.abs() > (3 << (suffix_length - 1)) && suffix_length < 6 {
            suffix_length += 1;
        }
    }

    let mut zeros_left = if total_coeff < max_coeff {
        if max_coeff == 4 {
            read_total_zeros_chroma_dc(r, total_coeff)?
        } else {
            read_vlc_u8(r, total_zeros_table(total_coeff))? as usize
        }
    } else {
        0
    };

    let mut coeff_num = total_coeff as isize - 1 + zeros_left as isize;
    for i in 0..total_coeff {
        if !(0..max_coeff as isize).contains(&coeff_num) {
            return Err(Error::invalid("CAVLC coeff index OOB"));
        }
        levels[coeff_num as usize] = coeff_level[i];
        if i + 1 == total_coeff {
            break;
        }
        let run = if zeros_left > 0 {
            let rb = if zeros_left > 6 {
                read_vlc_u8(r, run_before_table(7))?
            } else {
                read_vlc_u8(r, run_before_table(zeros_left))?
            };
            rb as usize
        } else {
            0
        };
        zeros_left -= run;
        coeff_num -= 1 + run as isize;
    }

    Ok((total_coeff, levels))
}

/// Encode residual levels already in zigzag order (length `max_coeff`).
pub fn cavlc_encode_block(
    w: &mut BitWriter,
    n_c: i32,
    levels_zz: &[i32],
    max_coeff: usize,
) -> Result<usize> {
    let mut nz: Vec<(usize, i32)> = Vec::new();
    for (i, &lvl) in levels_zz.iter().take(max_coeff).enumerate() {
        if lvl != 0 {
            nz.push((i, lvl));
        }
    }
    let total_coeff = nz.len();
    if total_coeff == 0 {
        write_coeff_token(w, n_c, 0, 0, max_coeff)?;
        return Ok(0);
    }

    let mut trailing_ones = 0usize;
    for &(_, lvl) in nz.iter().rev() {
        if lvl.abs() == 1 && trailing_ones < 3 {
            trailing_ones += 1;
        } else {
            break;
        }
    }

    write_coeff_token(w, n_c, total_coeff, trailing_ones, max_coeff)?;

    for i in 0..trailing_ones {
        let lvl = nz[total_coeff - 1 - i].1;
        w.write_bit(if lvl < 0 { 1 } else { 0 });
    }

    let mut suffix_length = if total_coeff > 10 && trailing_ones < 3 {
        1
    } else {
        0
    };
    for i in trailing_ones..total_coeff {
        let mut lvl = nz[total_coeff - 1 - i].1;
        if i == trailing_ones && trailing_ones < 3 {
            // Encode |level|-1 (first remaining cannot be ±1).
            lvl += if lvl > 0 { -1 } else { 1 };
        }
        write_level(w, lvl, suffix_length);
        // suffix adapt uses the *original* level magnitude
        let orig = nz[total_coeff - 1 - i].1;
        if suffix_length == 0 {
            suffix_length = 1;
        }
        if orig.abs() > (3 << (suffix_length - 1)) && suffix_length < 6 {
            suffix_length += 1;
        }
    }

    let highest = nz[total_coeff - 1].0;
    let total_zeros = highest - (total_coeff - 1);
    if total_coeff < max_coeff {
        if max_coeff == 4 {
            write_total_zeros_chroma_dc(w, total_coeff, total_zeros)?;
        } else {
            write_vlc_u8(w, total_zeros_table(total_coeff), total_zeros as u8)?;
        }
    }

    let mut zeros_left = total_zeros;
    for i in (1..total_coeff).rev() {
        let run = nz[i].0 - nz[i - 1].0 - 1;
        if zeros_left > 0 {
            if zeros_left > 6 {
                write_vlc_u8(w, run_before_table(7), run as u8)?;
            } else {
                write_vlc_u8(w, run_before_table(zeros_left), run as u8)?;
            }
        }
        zeros_left = zeros_left.saturating_sub(run);
    }
    Ok(total_coeff)
}

fn read_coeff_token(r: &mut BitReader<'_>, n_c: i32, max_coeff: usize) -> Result<(usize, usize)> {
    if max_coeff == 4 {
        return read_coeff_token_from_table(r, coeff_token_table(4));
    }
    read_coeff_token_from_table(r, coeff_token_table(nc_category(n_c)))
}

fn write_coeff_token(
    w: &mut BitWriter,
    n_c: i32,
    total_coeff: usize,
    trailing_ones: usize,
    max_coeff: usize,
) -> Result<()> {
    if max_coeff == 4 {
        for e in coeff_token_table(4) {
            if e.total_coeff as usize == total_coeff && e.trailing_ones as usize == trailing_ones {
                w.write_bits(e.bits, u32::from(e.len));
                return Ok(());
            }
        }
        return Err(Error::invalid("chroma DC coeff_token"));
    }
    let table = coeff_token_table(nc_category(n_c));
    for e in table {
        if e.total_coeff as usize == total_coeff && e.trailing_ones as usize == trailing_ones {
            w.write_bits(e.bits, u32::from(e.len));
            return Ok(());
        }
    }
    Err(Error::invalid(format!(
        "no coeff_token for tc={total_coeff} t1={trailing_ones} nC={n_c}"
    )))
}

fn read_coeff_token_from_table(
    r: &mut BitReader<'_>,
    table: &[CoeffTokenCode],
) -> Result<(usize, usize)> {
    let mut acc = 0u32;
    for len in 1..=17u8 {
        let bit = u32::from(r.read_bit()?);
        acc = (acc << 1) | bit;
        for e in table {
            if e.len == len && e.bits == acc {
                return Ok((e.total_coeff as usize, e.trailing_ones as usize));
            }
        }
    }
    Err(Error::invalid("coeff_token not found"))
}

fn read_level(r: &mut BitReader<'_>, suffix_length: i32) -> Result<i32> {
    let mut level_prefix = 0u32;
    while r.read_bit()? == 0 {
        level_prefix += 1;
        // Spec allows extended escapes with prefix ≥ 16; cap runaway streams.
        if level_prefix > 31 {
            return Err(Error::invalid("level_prefix too long"));
        }
    }

    let (level_suffix_size, level_code_base) = if level_prefix < 14 {
        (suffix_length as u32, (level_prefix as i32) << suffix_length)
    } else if level_prefix == 14 {
        if suffix_length == 0 {
            (4, 14)
        } else {
            (suffix_length as u32, (14i32) << suffix_length)
        }
    } else if level_prefix == 15 {
        // level_prefix == 15: levelCode = (15 << suffixLength) + levelSuffix,
        // plus an extra +15 when suffixLength == 0 (ITU-T 9.2.2 / JM), so the
        // effective base is 30 — codes 14..29 already used the prefix-14 path.
        let base = if suffix_length == 0 {
            30
        } else {
            15i32 << suffix_length
        };
        (12, base)
    } else {
        // Extended escape (level_prefix ≥ 16): suffix is (prefix − 3) bits.
        let suffix_size = level_prefix - 3;
        let base = (15i32 << suffix_length) + ((1i32 << (level_prefix as i32 - 3)) - 4096);
        (suffix_size, base)
    };

    let level_suffix = if level_suffix_size > 0 {
        r.read_bits(level_suffix_size)? as i32
    } else {
        0
    };
    let level_code = level_code_base + level_suffix;

    let level = if (level_code & 1) == 0 {
        (level_code + 2) >> 1
    } else {
        -((level_code + 1) >> 1)
    };
    Ok(level)
}

fn write_level(w: &mut BitWriter, level: i32, suffix_length: i32) {
    let level_code = if level > 0 {
        (level << 1) - 2
    } else {
        (-level << 1) - 1
    };

    if suffix_length == 0 {
        if level_code < 14 {
            for _ in 0..level_code {
                w.write_bit(0);
            }
            w.write_bit(1);
        } else if level_code < 30 {
            for _ in 0..14 {
                w.write_bit(0);
            }
            w.write_bit(1);
            w.write_bits((level_code - 14) as u32, 4);
        } else {
            // Escape: level_prefix == 15 with a 12-bit suffix. For
            // suffix_length == 0 the decoder base is 30 (not 15): codes 14..29
            // already consumed the prefix-14 + 4-bit-suffix path.
            let rem = (level_code - 30) as u32;
            if rem < 4096 {
                for _ in 0..15 {
                    w.write_bit(0);
                }
                w.write_bit(1);
                w.write_bits(rem, 12);
            } else {
                let mut p = 16u32;
                while rem > (1u32 << (p - 2)) - 4097 {
                    p += 1;
                }
                for _ in 0..p {
                    w.write_bit(0);
                }
                w.write_bit(1);
                w.write_bits(rem - ((1 << (p - 3)) - 4096), p - 3);
            }
        }
        return;
    }

    let level_prefix = level_code >> suffix_length;
    let level_suffix = level_code & ((1 << suffix_length) - 1);
    if level_prefix < 15 {
        for _ in 0..level_prefix {
            w.write_bit(0);
        }
        w.write_bit(1);
        w.write_bits(level_suffix as u32, suffix_length as u32);
        return;
    }
    // Prefix ≥ 15: 12-bit escape, or extended escape when rem does not fit.
    let base = 15i32 << suffix_length;
    let rem = (level_code - base) as u32;
    if rem < 4096 {
        for _ in 0..15 {
            w.write_bit(0);
        }
        w.write_bit(1);
        w.write_bits(rem, 12);
        return;
    }
    let mut p = 16u32;
    while rem > (1u32 << (p - 2)) - 4097 {
        p += 1;
    }
    for _ in 0..p {
        w.write_bit(0);
    }
    w.write_bit(1);
    w.write_bits(rem - ((1 << (p - 3)) - 4096), p - 3);
}

fn read_vlc_u8(r: &mut BitReader<'_>, table: &[(u32, u8, u8)]) -> Result<u8> {
    let mut acc = 0u32;
    for len in 1..=16u8 {
        acc = (acc << 1) | u32::from(r.read_bit()?);
        for &(bits, l, val) in table {
            if l == len && bits == acc {
                return Ok(val);
            }
        }
    }
    Err(Error::invalid("VLC not found"))
}

fn write_vlc_u8(w: &mut BitWriter, table: &[(u32, u8, u8)], value: u8) -> Result<()> {
    for &(bits, len, val) in table {
        if val == value {
            w.write_bits(bits, u32::from(len));
            return Ok(());
        }
    }
    Err(Error::invalid(format!("VLC missing value {value}")))
}

fn read_total_zeros_chroma_dc(r: &mut BitReader<'_>, total_coeff: usize) -> Result<usize> {
    static T: [&[(u32, u8, u8)]; 4] = [
        &[],
        &[(0b1, 1, 0), (0b01, 2, 1), (0b001, 3, 2), (0b000, 3, 3)],
        &[(0b1, 1, 0), (0b01, 2, 1), (0b00, 2, 2)],
        &[(0b1, 1, 0), (0b0, 1, 1)],
    ];
    if !(1..=3).contains(&total_coeff) {
        return Ok(0);
    }
    Ok(read_vlc_u8(r, T[total_coeff])? as usize)
}

fn write_total_zeros_chroma_dc(w: &mut BitWriter, total_coeff: usize, zeros: usize) -> Result<()> {
    static T: [&[(u32, u8, u8)]; 4] = [
        &[],
        &[(0b1, 1, 0), (0b01, 2, 1), (0b001, 3, 2), (0b000, 3, 3)],
        &[(0b1, 1, 0), (0b01, 2, 1), (0b00, 2, 2)],
        &[(0b1, 1, 0), (0b0, 1, 1)],
    ];
    write_vlc_u8(w, T[total_coeff], zeros as u8)
}

/// Convert zigzag levels to raster 4×4.
pub fn zigzag_to_raster(levels: &[i32; 16]) -> [i32; 16] {
    let mut out = [0i32; 16];
    for i in 0..16 {
        out[ZIGZAG4[i]] = levels[i];
    }
    out
}

/// Convert raster 4×4 to zigzag levels.
pub fn raster_to_zigzag(block: &[i32; 16]) -> [i32; 16] {
    let mut out = [0i32; 16];
    for i in 0..16 {
        out[i] = block[ZIGZAG4[i]];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cavlc_roundtrip_sparse() {
        let patterns: [[i32; 16]; 4] = [
            [0; 16],
            {
                let mut a = [0; 16];
                a[0] = 5;
                a
            },
            {
                let mut a = [0; 16];
                a[0] = 3;
                a[1] = -1;
                a[4] = 2;
                a
            },
            {
                let mut a = [0; 16];
                a[0] = 1;
                a[1] = -1;
                a[2] = 1;
                a
            },
        ];
        for levels in patterns {
            let mut w = BitWriter::new();
            cavlc_encode_block(&mut w, 0, &levels, 16).unwrap();
            w.write_rbsp_trailing_bits();
            let bytes = w.into_bytes();
            let mut r = BitReader::new(&bytes);
            let (tc, out) = cavlc_decode_block(&mut r, 0, 16).unwrap();
            assert_eq!(out, levels, "tc={tc}");
        }
    }

    #[test]
    fn cavlc_roundtrip_ac15_and_nc() {
        for n_c in [0, 2, 5, 8] {
            for seed in 0..40i32 {
                let mut levels = [0i32; 16];
                // Pseudo-random sparse AC (max_coeff=15 packing).
                for i in 0..15 {
                    let v = ((seed * 17 + i * 3) % 11) - 5;
                    if v.abs() <= 2 || (seed + i) % 3 == 0 {
                        levels[i as usize] = v;
                    }
                }
                let mut w = BitWriter::new();
                cavlc_encode_block(&mut w, n_c, &levels, 15).unwrap();
                w.write_rbsp_trailing_bits();
                let bytes = w.into_bytes();
                let mut r = BitReader::new(&bytes);
                let (_, out) = cavlc_decode_block(&mut r, n_c, 15).unwrap();
                assert_eq!(out, levels, "nC={n_c} seed={seed}");
            }
        }
    }

    /// |level| ≥ 16 with suffix_length still 0 hits the prefix-15 escape whose
    /// base must be 30 (not 15). A wrong base is self-consistent in our codec
    /// but rejected / misread by rusty_h264 and FFmpeg.
    #[test]
    fn large_level_suffix0_escape_matches_rusty() {
        use rusty_h264_common::BitReader as RustyBitReader;
        let levels: [i32; 16] = {
            let mut a = [0; 16];
            a[0] = 16;
            a[1] = -17;
            a[5] = 20;
            a
        };
        for nc in [0, 2, 5] {
            let mut w = BitWriter::new();
            cavlc_encode_block(&mut w, nc, &levels, 16).unwrap();
            w.write_rbsp_trailing_bits();
            let bytes = w.into_bytes();
            let mut r = RustyBitReader::new(&bytes);
            let (out, _) = rusty_h264_common::cavlc::decode_residual_block(&mut r, 16, nc)
                .unwrap_or_else(|_| panic!("rusty reject nC={nc} levels={levels:?}"));
            assert_eq!(&out[..], &levels[..], "nC={nc}");
        }
    }

    /// Broad bit-exact differential vs rusty encode/decode (catches escape,
    /// suffix adapt, total_zeros, run_before disagreements).
    #[test]
    fn random_blocks_bitexact_with_rusty() {
        use rusty_h264_common::cavlc::{decode_residual_block, encode_residual_block};
        use rusty_h264_common::{BitReader as RustyBitReader, BitWriter as RustyWriter};

        let mut state = 0xC0FFEE_u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state
        };
        let mut fails = 0usize;
        for trial in 0..2000usize {
            let max_coeff = if next() % 3 == 0 { 15usize } else { 16 };
            let nc = if max_coeff == 4 {
                -1
            } else {
                (next() % 17) as i32
            };
            let mut levels = [0i32; 16];
            let density = 1 + (next() % 8);
            for i in 0..max_coeff {
                if next() % density == 0 {
                    let mag = 1 + (next() % 64) as i32;
                    levels[i] = if next() & 1 == 0 { mag } else { -mag };
                }
            }
            // Our encode → rusty decode
            let mut w = BitWriter::new();
            let tc = cavlc_encode_block(&mut w, nc, &levels, max_coeff).unwrap();
            w.write_rbsp_trailing_bits();
            let ours = w.into_bytes();
            let mut rr = RustyBitReader::new(&ours);
            match decode_residual_block(&mut rr, max_coeff, nc) {
                Ok((out, t)) if t as usize == tc && out[..max_coeff] == levels[..max_coeff] => {}
                other => {
                    fails += 1;
                    if fails <= 8 {
                        eprintln!(
                            "ours→rusty FAIL trial={trial} nc={nc} max={max_coeff} levels={:?} got={other:?}",
                            &levels[..max_coeff]
                        );
                        let mut rw = RustyWriter::new();
                        encode_residual_block(&mut rw, &levels, max_coeff, nc);
                        rw.rbsp_trailing_bits();
                        eprintln!("  ours_bytes ={:02x?}", ours);
                        eprintln!("  rusty_bytes={:02x?}", rw.into_bytes());
                    }
                }
            }
            // Rusty encode → our decode
            let mut rw = RustyWriter::new();
            encode_residual_block(&mut rw, &levels, max_coeff, nc);
            rw.rbsp_trailing_bits();
            let rusty_bytes = rw.into_bytes();
            let mut r = BitReader::new(&rusty_bytes);
            match cavlc_decode_block(&mut r, nc, max_coeff) {
                Ok((t, out)) if t == tc && out[..max_coeff] == levels[..max_coeff] => {}
                other => {
                    fails += 1;
                    if fails <= 8 {
                        eprintln!(
                            "rusty→ours FAIL trial={trial} nc={nc} max={max_coeff} levels={:?} got={other:?}",
                            &levels[..max_coeff]
                        );
                    }
                }
            }
        }
        assert_eq!(fails, 0, "{fails} differential CAVLC failures");
    }

    /// Differential test: bitstreams produced by our CAVLC encoder must be
    /// readable by the spec-conformant VLC tables that the production decoder
    /// (`rusty_h264-decoder`) is built on. The old `COEFF_NC4/NC8 = COEFF_NC2`
    /// alias made nC>=4 blocks self-consistent but invisible to a real decoder.
    #[test]
    fn spec_decoder_reads_our_nc4_and_nc8_blocks() {
        use rusty_h264_common::BitReader as RustyBitReader;

        // Blocks with enough nonzeros to exercise nC 4..7 (table 2) and >=8
        // (table 3): dense coefficients force large neighbour TotalCoeff.
        let dense: [i32; 16] = [1, -2, 3, -1, 1, 1, -1, 2, -3, 1, -1, 1, 1, -1, 1, -1];
        let sparse: [i32; 16] = [0, 0, 1, -1, 0, 2, 0, 0, 0, 0, -1, 0, 0, 0, 0, 0];
        let large: [i32; 16] = [17, -9, 4, 0, -3, 12, 0, 1, -1, 0, 0, 8, -6, 2, 0, -1];
        let ac15_dense: [i32; 16] = {
            let mut a = [0; 16];
            for i in 0..15 {
                a[i] = if i % 3 == 0 { 5 - (i as i32) } else { 0 };
            }
            a
        };

        for nc in [0, 1, 2, 3, 4, 5, 7, 8, 9, 16] {
            for (levels, max_coeff) in [
                (&dense[..], 16usize),
                (&sparse[..], 16),
                (&large[..], 16),
                (&ac15_dense[..], 15),
            ] {
                let mut packed = [0i32; 16];
                packed[..max_coeff].copy_from_slice(&levels[..max_coeff]);
                let mut w = BitWriter::new();
                cavlc_encode_block(&mut w, nc, &packed, max_coeff).unwrap();
                w.write_rbsp_trailing_bits();
                let bytes = w.into_bytes();

                let mut r = RustyBitReader::new(&bytes);
                let (out, total) =
                    rusty_h264_common::cavlc::decode_residual_block(&mut r, max_coeff, nc)
                        .unwrap_or_else(|_| {
                            panic!("spec decoder reject nC={nc} max={max_coeff} levels={packed:?}")
                        });
                assert_eq!(
                    &out[..max_coeff],
                    &packed[..max_coeff],
                    "nC={nc} max={max_coeff}: spec decoder decoded different coefficients"
                );
                assert_eq!(
                    total as usize,
                    packed[..max_coeff].iter().filter(|&&v| v != 0).count()
                );
            }
        }
    }

    #[test]
    fn level_escape_roundtrip_across_suffix_lengths() {
        // level_prefix == 15 escape: the decode base must be (15 << suffix_length),
        // matching the encoder and ITU-T 9.3.2.1. The old decoder used a hardcoded
        // base of 30, which desynced for suffix_length >= 2.
        for suffix_length in 0..=6i32 {
            let base = if suffix_length == 0 {
                30
            } else {
                15 << suffix_length
            };
            // 12-bit suffix caps the escape at level_code = (15 << suffix_length) + 4095;
            // delta 4080 keeps every case representable (suffix_length=0 → max 4110).
            for delta in [0i32, 1, 100, 4080] {
                let level_code = base + delta;
                let level = if level_code % 2 == 0 {
                    (level_code + 2) >> 1
                } else {
                    -((level_code + 1) >> 1)
                };
                let mut w = BitWriter::new();
                write_level(&mut w, level, suffix_length);
                w.write_rbsp_trailing_bits();
                let bytes = w.into_bytes();
                let mut r = BitReader::new(&bytes);
                assert_eq!(
                    read_level(&mut r, suffix_length).unwrap(),
                    level,
                    "suffix_length={suffix_length} level_code={level_code}"
                );
            }
        }
    }
}
