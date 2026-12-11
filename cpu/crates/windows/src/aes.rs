//! AES-128/192/256 block cipher with ECB/CBC helpers, used by the
//! `bcrypt.dll` symmetric-key surface.
//!
//! This is a straight FIPS-197 implementation over the 4x4 state; it is
//! not constant-time and must not be used to protect host secrets. It only
//! backs guest `BCryptEncrypt`/`BCryptDecrypt` calls.

const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const RCON: [u8; 11] = [
    0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36,
];

fn xtime(value: u8) -> u8 {
    (value << 1) ^ if value & 0x80 != 0 { 0x1b } else { 0 }
}

fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    product
}

fn inv_sbox() -> [u8; 256] {
    let mut inverse = [0u8; 256];
    for (i, value) in SBOX.iter().enumerate() {
        inverse[*value as usize] = i as u8;
    }
    inverse
}

/// Expanded AES key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AesKey {
    round_keys: Vec<[u8; 16]>,
    rounds: usize,
}

impl AesKey {
    /// Expand a 16-, 24- or 32-byte key. Returns `None` for other lengths.
    #[must_use]
    pub fn new(key: &[u8]) -> Option<Self> {
        let nk = match key.len() {
            16 => 4,
            24 => 6,
            32 => 8,
            _ => return None,
        };
        let rounds = nk + 6;
        let total_words = 4 * (rounds + 1);
        let mut words = vec![[0u8; 4]; total_words];
        for (i, word) in words.iter_mut().take(nk).enumerate() {
            word.copy_from_slice(&key[i * 4..i * 4 + 4]);
        }
        for i in nk..total_words {
            let mut temp = words[i - 1];
            if i % nk == 0 {
                temp = [
                    SBOX[temp[1] as usize] ^ RCON[i / nk],
                    SBOX[temp[2] as usize],
                    SBOX[temp[3] as usize],
                    SBOX[temp[0] as usize],
                ];
            } else if nk > 6 && i % nk == 4 {
                temp = [
                    SBOX[temp[0] as usize],
                    SBOX[temp[1] as usize],
                    SBOX[temp[2] as usize],
                    SBOX[temp[3] as usize],
                ];
            }
            let previous = words[i - nk];
            words[i] = [
                previous[0] ^ temp[0],
                previous[1] ^ temp[1],
                previous[2] ^ temp[2],
                previous[3] ^ temp[3],
            ];
        }
        let mut round_keys = Vec::with_capacity(rounds + 1);
        for round in 0..=rounds {
            let mut block = [0u8; 16];
            for column in 0..4 {
                block[column * 4..column * 4 + 4]
                    .copy_from_slice(&words[round * 4 + column]);
            }
            round_keys.push(block);
        }
        Some(Self { round_keys, rounds })
    }

    /// Number of AES rounds (10/12/14).
    #[must_use]
    pub const fn rounds(&self) -> usize {
        self.rounds
    }

    fn add_round_key(state: &mut [u8; 16], key: &[u8; 16]) {
        for (byte, k) in state.iter_mut().zip(key.iter()) {
            *byte ^= k;
        }
    }

    fn sub_bytes(state: &mut [u8; 16]) {
        for byte in state.iter_mut() {
            *byte = SBOX[*byte as usize];
        }
    }

    fn inv_sub_bytes(state: &mut [u8; 16], inverse: &[u8; 256]) {
        for byte in state.iter_mut() {
            *byte = inverse[*byte as usize];
        }
    }

    /// State is column-major: `state[row + 4 * column]`.
    fn shift_rows(state: &mut [u8; 16]) {
        let copy = *state;
        for row in 1..4usize {
            for column in 0..4usize {
                state[row + 4 * column] = copy[row + 4 * ((column + row) % 4)];
            }
        }
    }

    fn inv_shift_rows(state: &mut [u8; 16]) {
        let copy = *state;
        for row in 1..4usize {
            for column in 0..4usize {
                state[row + 4 * column] = copy[row + 4 * ((column + 4 - row) % 4)];
            }
        }
    }

    fn mix_columns(state: &mut [u8; 16]) {
        for column in 0..4usize {
            let at = column * 4;
            let (a0, a1, a2, a3) = (state[at], state[at + 1], state[at + 2], state[at + 3]);
            state[at] = xtime(a0) ^ (xtime(a1) ^ a1) ^ a2 ^ a3;
            state[at + 1] = a0 ^ xtime(a1) ^ (xtime(a2) ^ a2) ^ a3;
            state[at + 2] = a0 ^ a1 ^ xtime(a2) ^ (xtime(a3) ^ a3);
            state[at + 3] = (xtime(a0) ^ a0) ^ a1 ^ a2 ^ xtime(a3);
        }
    }

    fn inv_mix_columns(state: &mut [u8; 16]) {
        for column in 0..4usize {
            let at = column * 4;
            let (a0, a1, a2, a3) = (state[at], state[at + 1], state[at + 2], state[at + 3]);
            state[at] = gmul(a0, 0x0e) ^ gmul(a1, 0x0b) ^ gmul(a2, 0x0d) ^ gmul(a3, 0x09);
            state[at + 1] = gmul(a0, 0x09) ^ gmul(a1, 0x0e) ^ gmul(a2, 0x0b) ^ gmul(a3, 0x0d);
            state[at + 2] = gmul(a0, 0x0d) ^ gmul(a1, 0x09) ^ gmul(a2, 0x0e) ^ gmul(a3, 0x0b);
            state[at + 3] = gmul(a0, 0x0b) ^ gmul(a1, 0x0d) ^ gmul(a2, 0x09) ^ gmul(a3, 0x0e);
        }
    }

    /// Encrypt one 16-byte block in place.
    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        Self::add_round_key(block, &self.round_keys[0]);
        for round_key in &self.round_keys[1..self.rounds] {
            Self::sub_bytes(block);
            Self::shift_rows(block);
            Self::mix_columns(block);
            Self::add_round_key(block, round_key);
        }
        Self::sub_bytes(block);
        Self::shift_rows(block);
        Self::add_round_key(block, &self.round_keys[self.rounds]);
    }

    /// Decrypt one 16-byte block in place.
    pub fn decrypt_block(&self, block: &mut [u8; 16]) {
        let inverse = inv_sbox();
        Self::add_round_key(block, &self.round_keys[self.rounds]);
        for round_key in self.round_keys[1..self.rounds].iter().rev() {
            Self::inv_shift_rows(block);
            Self::inv_sub_bytes(block, &inverse);
            Self::add_round_key(block, round_key);
            Self::inv_mix_columns(block);
        }
        Self::inv_shift_rows(block);
        Self::inv_sub_bytes(block, &inverse);
        Self::add_round_key(block, &self.round_keys[0]);
    }

    /// CBC-encrypt `data` (a multiple of 16 bytes) in place, updating `iv`
    /// to the last ciphertext block.
    pub fn encrypt_cbc(&self, iv: &mut [u8; 16], data: &mut [u8]) {
        for chunk in data.chunks_exact_mut(16) {
            for (byte, iv_byte) in chunk.iter_mut().zip(iv.iter()) {
                *byte ^= *iv_byte;
            }
            let mut block = [0u8; 16];
            block.copy_from_slice(chunk);
            self.encrypt_block(&mut block);
            chunk.copy_from_slice(&block);
            *iv = block;
        }
    }

    /// CBC-decrypt `data` in place, updating `iv` to the last ciphertext
    /// block (the value needed to continue a stream).
    pub fn decrypt_cbc(&self, iv: &mut [u8; 16], data: &mut [u8]) {
        for chunk in data.chunks_exact_mut(16) {
            let mut cipher = [0u8; 16];
            cipher.copy_from_slice(chunk);
            let mut block = cipher;
            self.decrypt_block(&mut block);
            for (byte, iv_byte) in block.iter_mut().zip(iv.iter()) {
                *byte ^= *iv_byte;
            }
            chunk.copy_from_slice(&block);
            *iv = cipher;
        }
    }

    /// Encrypt one block in ECB mode.
    pub fn encrypt_ecb(&self, data: &mut [u8]) {
        for chunk in data.chunks_exact_mut(16) {
            let mut block = [0u8; 16];
            block.copy_from_slice(chunk);
            self.encrypt_block(&mut block);
            chunk.copy_from_slice(&block);
        }
    }

    /// Decrypt one block in ECB mode.
    pub fn decrypt_ecb(&self, data: &mut [u8]) {
        for chunk in data.chunks_exact_mut(16) {
            let mut block = [0u8; 16];
            block.copy_from_slice(chunk);
            self.decrypt_block(&mut block);
            chunk.copy_from_slice(&block);
        }
    }
}

/// Append PKCS#7 padding to `data` (always adds at least one byte).
#[must_use]
pub fn pkcs7_pad(data: &[u8]) -> Vec<u8> {
    let pad = 16 - (data.len() % 16);
    let mut out = data.to_vec();
    out.extend(std::iter::repeat_n(pad as u8, pad));
    out
}

/// Strip PKCS#7 padding; `None` when the padding is malformed.
#[must_use]
pub fn pkcs7_unpad(data: &[u8]) -> Option<Vec<u8>> {
    let last = *data.last()? as usize;
    if last == 0 || last > 16 || last > data.len() {
        return None;
    }
    if data[data.len() - last..].iter().any(|b| *b as usize != last) {
        return None;
    }
    Some(data[..data.len() - last].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    fn block(bytes: &[u8]) -> [u8; 16] {
        let mut out = [0u8; 16];
        out.copy_from_slice(bytes);
        out
    }

    #[test]
    fn fips197_aes128_vector() {
        let key = AesKey::new(&hex("000102030405060708090a0b0c0d0e0f")).unwrap();
        let mut data = block(&hex("00112233445566778899aabbccddeeff"));
        key.encrypt_block(&mut data);
        assert_eq!(data.to_vec(), hex("69c4e0d86a7b0430d8cdb78070b4c55a"));
        key.decrypt_block(&mut data);
        assert_eq!(data.to_vec(), hex("00112233445566778899aabbccddeeff"));
    }

    #[test]
    fn fips197_aes192_vector() {
        let key =
            AesKey::new(&hex("000102030405060708090a0b0c0d0e0f1011121314151617")).unwrap();
        let mut data = block(&hex("00112233445566778899aabbccddeeff"));
        key.encrypt_block(&mut data);
        assert_eq!(data.to_vec(), hex("dda97ca4864cdfe06eaf70a0ec0d7191"));
        key.decrypt_block(&mut data);
        assert_eq!(data.to_vec(), hex("00112233445566778899aabbccddeeff"));
    }

    #[test]
    fn fips197_aes256_vector() {
        let key = AesKey::new(&hex(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        ))
        .unwrap();
        let mut data = block(&hex("00112233445566778899aabbccddeeff"));
        key.encrypt_block(&mut data);
        assert_eq!(data.to_vec(), hex("8ea2b7ca516745bfeafc49904b496089"));
        key.decrypt_block(&mut data);
        assert_eq!(data.to_vec(), hex("00112233445566778899aabbccddeeff"));
    }

    #[test]
    fn rejects_bad_key_lengths() {
        assert!(AesKey::new(&[0u8; 15]).is_none());
        assert!(AesKey::new(&[0u8; 20]).is_none());
        assert_eq!(AesKey::new(&[0u8; 16]).unwrap().rounds(), 10);
        assert_eq!(AesKey::new(&[0u8; 24]).unwrap().rounds(), 12);
        assert_eq!(AesKey::new(&[0u8; 32]).unwrap().rounds(), 14);
    }

    #[test]
    fn nist_cbc_aes256_vector() {
        let key = AesKey::new(&hex(
            "603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4",
        ))
        .unwrap();
        let mut iv = block(&hex("000102030405060708090a0b0c0d0e0f"));
        let mut data = hex("6bc1bee22e409f96e93d7e117393172a");
        key.encrypt_cbc(&mut iv, &mut data);
        assert_eq!(data, hex("f58c4c04d6e5f1ba779eabfb5f7bfbd6"));
        assert_eq!(iv.to_vec(), hex("f58c4c04d6e5f1ba779eabfb5f7bfbd6"));
        let mut iv = block(&hex("000102030405060708090a0b0c0d0e0f"));
        key.decrypt_cbc(&mut iv, &mut data);
        assert_eq!(data, hex("6bc1bee22e409f96e93d7e117393172a"));
    }

    #[test]
    fn pkcs7_round_trip_and_rejection() {
        for length in [0usize, 1, 15, 16, 17, 32] {
            let data = vec![0x5a; length];
            let padded = pkcs7_pad(&data);
            assert_eq!(padded.len() % 16, 0);
            assert!(padded.len() > length);
            assert_eq!(pkcs7_unpad(&padded), Some(data));
        }
        assert_eq!(pkcs7_unpad(&[0u8; 0]), None);
        assert_eq!(pkcs7_unpad(&[1, 2, 3]), None);
        let mut bad = vec![0u8; 16];
        bad[15] = 17;
        assert_eq!(pkcs7_unpad(&bad), None);
    }
}
