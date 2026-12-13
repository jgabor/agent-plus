//! AV1 multi-symbol range encoder (AV1 §8.2) with CDF adaptation (§8.2.6).
//!
//! CDFs are stored in inverse 15-bit fixed-point form: `icdf[i] = 32768 - cdf[i]`
//! with `icdf[nsyms - 1] = 0`.

/// 15-bit probability scale (`1 << 15`).
pub(crate) const PROB_TOP: u16 = 1 << 15;
/// `EC_PROB_SHIFT` (AV1 §8.2.1).
const EC_PROB_SHIFT: u32 = 6;
/// `EC_MIN_PROB` (AV1 §8.2.1).
const EC_MIN_PROB: u32 = 4;
/// Fixed 50/50 inverse CDF for equiprobable bits (`read_literal`).
const HALF_ICDF: u16 = 1 << 14;
/// Adaptation counter saturation limit (AV1 §8.2.6).
const COUNT_MAX: u8 = 32;

/// An adaptive multi-symbol CDF with its adaptation counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cdf<const N: usize> {
    pub(crate) icdf: [u16; N],
    pub(crate) count: u8,
}

impl<const N: usize> Cdf<N> {
    pub(crate) const fn new(icdf: [u16; N]) -> Self {
        Self { icdf, count: 0 }
    }

    /// Reset the adaptation counter to 0 for frame-end CDF inheritance (AV1 §7.20).
    #[inline]
    pub(crate) fn reset_counter(&mut self) {
        self.count = 0;
    }

    /// Update the CDF towards `symbol` in an `nsyms`-symbol alphabet (AV1 §8.2.6).
    #[inline]
    pub(crate) fn adapt(&mut self, symbol: usize, nsyms: usize) {
        debug_assert!(nsyms >= 2 && nsyms <= N);
        debug_assert!(symbol < nsyms);
        debug_assert_eq!(self.icdf[nsyms - 1], 0);
        let rate = 3 + u32::from(self.count >> 4) + nsyms.ilog2().min(2);
        for (i, p) in self.icdf[..nsyms - 1].iter_mut().enumerate() {
            if i < symbol {
                *p += (PROB_TOP - *p) >> rate;
            } else {
                *p -= *p >> rate;
            }
        }
        if self.count < COUNT_MAX {
            self.count += 1;
        }
    }
}

/// Multi-symbol arithmetic range encoder for one AV1 tile.
#[derive(Debug)]
pub(crate) struct RangeEncoder {
    low: u32,
    rng: u32,
    cnt: i32,
    /// Pending output bytes plus bit 8 carry flag, resolved in `finalize`.
    precarry: Vec<u16>,
    adapt: bool,
}

impl RangeEncoder {
    pub(crate) fn new(adapt: bool) -> Self {
        Self {
            low: 0,
            rng: u32::from(PROB_TOP),
            cnt: -9,
            precarry: Vec::with_capacity(4096),
            adapt,
        }
    }

    #[inline]
    fn bound(&self, icdf: u16, symbol: usize, nsyms: usize) -> u32 {
        (((self.rng >> 8) * (u32::from(icdf) >> EC_PROB_SHIFT)) >> (7 - EC_PROB_SHIFT))
            + EC_MIN_PROB * (nsyms - 1 - symbol) as u32
    }

    #[inline]
    fn normalize(&mut self, mut low: u32, rng: u32) {
        debug_assert!(rng > 0 && rng <= u32::from(PROB_TOP) * 2);
        // Shift until bit 15 of `rng` is set (`rng >= 32768`).
        let d = (rng.leading_zeros() as i32) - 16;
        debug_assert!((0..=15).contains(&d));
        let mut c = self.cnt;
        let mut s = c + d;
        if s >= 0 {
            c += 16;
            let mut m = (1u32 << c) - 1;
            if s >= 8 {
                self.precarry.push((low >> c) as u16);
                low &= m;
                c -= 8;
                m >>= 8;
            }
            self.precarry.push((low >> c) as u16);
            s = c + d - 24;
            low &= m;
        }
        self.low = low << d;
        self.rng = rng << d;
        self.cnt = s;
    }

    /// Encode `symbol` in `0..nsyms` using `icdf` without adapting.
    #[inline]
    pub(crate) fn encode_symbol_no_adapt(&mut self, symbol: usize, icdf: &[u16], nsyms: usize) {
        debug_assert!(nsyms >= 2 && symbol < nsyms && icdf.len() >= nsyms);
        let u = if symbol == 0 {
            self.rng
        } else {
            self.bound(icdf[symbol - 1], symbol - 1, nsyms)
        };
        let v = if symbol == nsyms - 1 {
            0
        } else {
            self.bound(icdf[symbol], symbol, nsyms)
        };
        debug_assert!(u > v && u <= self.rng);
        let low = self.low + (self.rng - u);
        let rng = u - v;
        self.normalize(low, rng);
    }

    /// Encode `symbol` in `0..nsyms` using an adaptive `Cdf`.
    #[inline]
    pub(crate) fn encode_symbol<const N: usize>(
        &mut self,
        symbol: usize,
        cdf: &mut Cdf<N>,
        nsyms: usize,
    ) {
        self.encode_symbol_no_adapt(symbol, &cdf.icdf, nsyms);
        if self.adapt {
            cdf.adapt(symbol, nsyms);
        }
    }

    /// Encode a binary symbol (`false` = 0, `true` = 1) using an adaptive 2-symbol CDF.
    #[inline]
    pub(crate) fn encode_bool(&mut self, bit: bool, cdf: &mut Cdf<2>) {
        self.encode_symbol(usize::from(bit), cdf, 2);
    }

    /// Encode a binary symbol using a fixed (non-adapting) inverse CDF for symbol 0.
    #[inline]
    pub(crate) fn encode_fixed_bool(&mut self, bit: bool, icdf0: u16) {
        let v = self.bound(icdf0, 0, 2);
        let (low, rng) = if bit {
            (self.low + (self.rng - v), v)
        } else {
            (self.low, self.rng - v)
        };
        self.normalize(low, rng);
    }

    /// Encode an equiprobable bit (`read_literal(1)`).
    #[inline]
    pub(crate) fn encode_bit(&mut self, bit: bool) {
        self.encode_fixed_bool(bit, HALF_ICDF);
    }

    /// Encode `nbits` raw equiprobable bits MSB-first (`read_literal(nbits)`).
    #[inline]
    pub(crate) fn encode_literal(&mut self, value: u32, nbits: u32) {
        for shift in (0..nbits).rev() {
            self.encode_bit(((value >> shift) & 1) != 0);
        }
    }

    /// Finish the tile and return the encoded bytes, including AV1 §8.2.4
    /// trailing bit (`1` at `trailingBitPosition`, followed by `0`s).
    pub(crate) fn finalize(mut self) -> Vec<u8> {
        // `self.rng >= 0x8000`, so the unique value `e` congruent to `0x4000 (mod 0x8000)`
        // in `[low, low + 0x8000)` lies inside `[low, low + rng)` and places a `1` at
        // `trailingBitPosition` followed solely by `0` bits.
        let mut e = ((self.low + 0x3FFF) & !0x7FFF) | 0x4000;
        let c = self.cnt + 16;
        debug_assert!((7..=15).contains(&c));
        self.precarry.push((e >> c) as u16);
        if self.cnt == -1 {
            // Bit 14 (the trailing `1`) sits at bit 7 of the following byte.
            e &= (1u32 << c) - 1;
            self.precarry.push((e >> 7) as u16);
        }

        // Propagate carries backwards across `precarry`.
        let mut out = vec![0u8; self.precarry.len()];
        let mut carry = 0u16;
        for (dst, &val) in out.iter_mut().rev().zip(self.precarry.iter().rev()) {
            let sum = val + carry;
            *dst = (sum & 0xFF) as u8;
            carry = sum >> 8;
        }
        debug_assert_eq!(carry, 0);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent minimal AV1 §8.2 symbol decoder for testing `RangeEncoder`
    /// in isolation (without any external crate).
    struct MiniDecoder<'a> {
        tile: &'a [u8],
        pos: usize,
        val: u32,
        rng: u32,
        total_renorm: usize,
    }

    impl<'a> MiniDecoder<'a> {
        fn new(tile: &'a [u8]) -> Self {
            let mut d = Self {
                tile,
                pos: 0,
                val: 0,
                rng: 1 << 15,
                total_renorm: 0,
            };
            let mut buf = 0u32;
            for _ in 0..15 {
                buf = (buf << 1) | d.read_raw_bit();
            }
            d.val = ((1 << 15) - 1) ^ buf;
            d
        }

        fn read_raw_bit(&mut self) -> u32 {
            let byte_idx = self.pos / 8;
            let bit_idx = 7 - (self.pos % 8);
            self.pos += 1;
            let byte = self.tile.get(byte_idx).copied().unwrap_or(0);
            u32::from((byte >> bit_idx) & 1)
        }

        fn decode_symbol<const N: usize>(
            &mut self,
            cdf: &mut Cdf<N>,
            nsyms: usize,
            adapt: bool,
        ) -> usize {
            let mut cur = self.rng;
            let mut sym = 0;
            let mut prev;
            loop {
                prev = cur;
                let icdf = if sym == nsyms - 1 {
                    0
                } else {
                    u32::from(cdf.icdf[sym])
                };
                cur = if sym == nsyms - 1 {
                    0
                } else {
                    (((self.rng >> 8) * (icdf >> EC_PROB_SHIFT)) >> (7 - EC_PROB_SHIFT))
                        + EC_MIN_PROB * (nsyms - 1 - sym) as u32
                };
                if self.val >= cur {
                    break;
                }
                sym += 1;
            }
            self.val -= cur;
            self.rng = prev - cur;
            let bits = (self.rng.leading_zeros() as usize) - 16;
            self.rng <<= bits;
            for _ in 0..bits {
                self.val = (self.val << 1) | (1 ^ self.read_raw_bit());
            }
            self.total_renorm += bits;
            if adapt {
                cdf.adapt(sym, nsyms);
            }
            sym
        }

        fn check_exit(&self) {
            let byte = self.total_renorm / 8;
            let last = *self.tile.get(byte).expect("trailing byte in bounds");
            let tail_bits = 8 - (self.total_renorm % 8);
            let tail = u32::from(last) & ((1 << tail_bits) - 1);
            assert_eq!(tail, 1 << (tail_bits - 1), "trailing bit mismatch");
            assert!(
                self.tile[byte + 1..].iter().all(|&b| b == 0),
                "non-zero padding after trailing bit"
            );
        }
    }

    #[test]
    fn roundtrip_many_symbols_and_carry_propagation() {
        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut next_u32 = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 32) as u32
        };

        for trial in 0..200 {
            let adapt = trial % 2 == 0;
            let mut enc = RangeEncoder::new(adapt);
            let mut enc_cdf4 = Cdf::new([24576, 16384, 8192, 0]);
            let mut enc_cdf2 = Cdf::new([30000, 0]);
            let mut enc_cdf13 = Cdf::new([
                30000, 27500, 25000, 22500, 20000, 17500, 15000, 12500, 10000, 7500, 5000, 2500, 0,
            ]);
            let len = 1 + (next_u32() as usize % 200);
            let mut expected = Vec::with_capacity(len);
            for _ in 0..len {
                let kind = next_u32() % 4;
                match kind {
                    0 => {
                        let s = (next_u32() % 4) as usize;
                        enc.encode_symbol(s, &mut enc_cdf4, 4);
                        expected.push((0u8, s));
                    }
                    1 => {
                        let b = (next_u32() & 1) != 0;
                        enc.encode_bool(b, &mut enc_cdf2);
                        expected.push((1u8, usize::from(b)));
                    }
                    2 => {
                        let s = (next_u32() % 13) as usize;
                        enc.encode_symbol(s, &mut enc_cdf13, 13);
                        expected.push((2u8, s));
                    }
                    _ => {
                        let b = (next_u32() & 1) != 0;
                        enc.encode_bit(b);
                        expected.push((3u8, usize::from(b)));
                    }
                }
            }
            let bytes = enc.finalize();

            let mut dec = MiniDecoder::new(&bytes);
            let mut dec_cdf4 = Cdf::new([24576, 16384, 8192, 0]);
            let mut dec_cdf2 = Cdf::new([30000, 0]);
            let mut dec_cdf13 = Cdf::new([
                30000, 27500, 25000, 22500, 20000, 17500, 15000, 12500, 10000, 7500, 5000, 2500, 0,
            ]);
            let mut half_cdf = Cdf::new([HALF_ICDF, 0]);
            for &(kind, sym) in &expected {
                let got = match kind {
                    0 => dec.decode_symbol(&mut dec_cdf4, 4, adapt),
                    1 => dec.decode_symbol(&mut dec_cdf2, 2, adapt),
                    2 => dec.decode_symbol(&mut dec_cdf13, 13, adapt),
                    _ => dec.decode_symbol(&mut half_cdf, 2, false),
                };
                assert_eq!(got, sym, "mismatch on trial {trial}");
            }
            dec.check_exit();
        }
    }

    #[test]
    fn carry_chain_all_ones() {
        // Force maximum carry propagation by coding many extreme-low-probability
        // symbols at the high end of the interval.
        let mut enc = RangeEncoder::new(false);
        let mut cdf = Cdf::new([32700, 0]);
        for _ in 0..500 {
            enc.encode_bool(true, &mut cdf);
        }
        let bytes = enc.finalize();
        let mut dec = MiniDecoder::new(&bytes);
        let mut dec_cdf = Cdf::new([32700, 0]);
        for _ in 0..500 {
            assert_eq!(dec.decode_symbol(&mut dec_cdf, 2, false), 1);
        }
        dec.check_exit();
    }
}
