//! Test-only helpers shared by the workspace's tests: builders for MP4 boxes
//! and Matroska (EBML) elements, written independently of `tagpatch`'s own
//! encoders so a test never checks a writer with its own reader, and one small
//! deterministic random number generator.
//!
//! Every builder panics on input it can't encode: these are for tests.
#![allow(
    clippy::missing_panics_doc,
    clippy::cast_possible_truncation,
    reason = "test helpers"
)]

// ------------------------------------------------------------------ RNG

/// xorshift64*: small, fast and reproducible, so robustness tests and test
/// signals are the same on every run and machine.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `[0, n)`.
    pub fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next_u64() % n as u64).unwrap()
    }

    /// Uniform in `[0, 1)`.
    #[expect(clippy::cast_precision_loss, reason = "24 bits fit an f32")]
    pub fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Uniform in `[-1, 1)`.
    pub fn next_f32_signed(&mut self) -> f32 {
        self.next_f32() * 2.0 - 1.0
    }
}

/// `src` with a few random bytes changed, inserted or removed.
pub fn mutate(src: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut v = src.to_vec();
    for _ in 0..1 + rng.below(4) {
        if v.is_empty() {
            break;
        }
        let at = rng.below(v.len());
        match rng.below(6) {
            0 => v[at] = 0xFF,
            1 => v[at] = 0x00,
            2 => v[at] ^= 1 << rng.below(8),
            3 => v.truncate(at),
            4 => {
                v.remove(at);
            }
            _ => v.insert(at, u8::try_from(rng.below(256)).unwrap()),
        }
    }
    v
}

// ------------------------------------------------------------------ MP4

/// A box with a 32-bit size.
pub fn bx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(body.len() + 8).unwrap();
    [&size.to_be_bytes()[..], typ, body].concat()
}

/// A "full box": version and flags (all zero), then `body`.
pub fn fbx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    bx(typ, &[&[0u8; 4][..], body].concat())
}

/// A box with a 64-bit size field.
pub fn bx64(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u64::try_from(body.len() + 16).unwrap();
    [&1u32.to_be_bytes()[..], typ, &size.to_be_bytes(), body].concat()
}

// ------------------------------------------------------------------ EBML

/// An element ID as written: big-endian, without leading zero bytes.
pub fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    let skip = b.iter().take_while(|x| **x == 0).count();
    b[skip..].to_vec()
}

/// A size field of exactly `len` bytes.
pub fn vint(v: u64, len: usize) -> Vec<u8> {
    assert!(v < (1u64 << (7 * len)) - 1);
    let mut b = v.to_be_bytes()[8 - len..].to_vec();
    b[0] |= 0x80 >> (len - 1);
    b
}

fn shortest(v: u64) -> usize {
    (1..=8).find(|n| v < (1u64 << (7 * n)) - 1).unwrap()
}

/// An element with the shortest size field.
pub fn el(id: u32, body: &[u8]) -> Vec<u8> {
    el_sized(id, body, shortest(body.len() as u64))
}

/// An element whose size field is `len` bytes wide.
pub fn el_sized(id: u32, body: &[u8], len: usize) -> Vec<u8> {
    [id_bytes(id), vint(body.len() as u64, len), body.to_vec()].concat()
}

/// An element of unknown size (an 8-byte all-ones size field).
pub fn el_open(id: u32, body: &[u8]) -> Vec<u8> {
    [
        &id_bytes(id)[..],
        &[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
        body,
    ]
    .concat()
}

/// An unsigned integer element, in the fewest bytes (at least one).
pub fn uint(id: u32, v: u64) -> Vec<u8> {
    let b = v.to_be_bytes();
    let skip = b.iter().take_while(|x| **x == 0).count().min(7);
    el(id, &b[skip..])
}

/// An unsigned integer element with a fixed 8-byte payload.
pub fn uint8(id: u32, v: u64) -> Vec<u8> {
    el(id, &v.to_be_bytes())
}

pub fn text(id: u32, s: &str) -> Vec<u8> {
    el(id, s.as_bytes())
}

/// A Void element of exactly `total` bytes (`total >= 2`).
pub fn void(total: usize) -> Vec<u8> {
    assert!(total >= 2);
    let len = (1..=8)
        .find(|l| total - 1 - l < (1usize << (7 * l)) - 1)
        .unwrap();
    let mut v = vec![0xEC];
    v.extend(vint((total - 1 - len) as u64, len));
    v.resize(total, 0);
    v
}

/// IEEE CRC-32, bit by bit (independent of `crc32fast`).
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// A master element whose body starts with a CRC-32 of the rest.
pub fn el_crc(id: u32, children: &[u8]) -> Vec<u8> {
    let crc = crc32(children).to_le_bytes();
    el(id, &[&[0xBF, 0x84][..], &crc, children].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_encodings() {
        assert_eq!(bx(b"free", &[]), b"\0\0\0\x08free");
        assert_eq!(bx64(b"mdat", &[7]).len(), 17);
        assert_eq!(id_bytes(0x1A45_DFA3), [0x1A, 0x45, 0xDF, 0xA3]);
        assert_eq!(el(0xEC, &[0; 3]), [0xEC, 0x83, 0, 0, 0]);
        assert_eq!(
            el_sized(0xA3, b"x", 8),
            [0xA3, 1, 0, 0, 0, 0, 0, 0, 1, b'x']
        );
        assert_eq!(uint(0x83, 0), [0x83, 0x81, 0]);
        assert_eq!(void(130).len(), 130);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn the_rng_is_reproducible() {
        let (mut a, mut b) = (Rng::new(3), Rng::new(3));
        assert_eq!(a.next_u64(), b.next_u64());
        assert!((0.0..1.0).contains(&a.next_f32()));
        assert!(a.below(10) < 10);
    }
}
