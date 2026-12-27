//! CRC-32C (Castagnoli, reflected polynomial 0x82F63B78) and CRC-32 (IEEE,
//! 0xEDB88320), the one implementation the on-disk formats here use for each.
//! Each format picks its own initial value and whether the result is
//! inverted.

/// Tables for eight bytes at a time.
const fn tables(poly: u32) -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ poly } else { c >> 1 };
            bit += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut k = 1;
        while k < 8 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            k += 1;
        }
        i += 1;
    }
    t
}

static TABLES: [[u32; 256]; 8] = tables(0x82F6_3B78);
static IEEE_TABLES: [[u32; 256]; 8] = tables(0xEDB8_8320);

/// The state after `data`, from the state `crc`: no inversion at either end.
pub fn raw(crc: u32, data: &[u8]) -> u32 {
    update(&TABLES, crc, data)
}

/// CRC-32 (IEEE) with no inversion at either end.
pub fn ieee_raw(crc: u32, data: &[u8]) -> u32 {
    update(&IEEE_TABLES, crc, data)
}

fn update(t: &[[u32; 256]; 8], mut crc: u32, data: &[u8]) -> u32 {
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let lo = crc ^ u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        crc = t[7][(lo & 0xFF) as usize]
            ^ t[6][((lo >> 8) & 0xFF) as usize]
            ^ t[5][((lo >> 16) & 0xFF) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][c[4] as usize]
            ^ t[2][c[5] as usize]
            ^ t[1][c[6] as usize]
            ^ t[0][c[7] as usize];
    }
    for &b in chunks.remainder() {
        crc = (crc >> 8) ^ t[0][((crc ^ u32::from(b)) & 0xFF) as usize];
    }
    crc
}

/// The usual CRC-32C: all ones to start with, inverted at the end.
pub fn standard(data: &[u8]) -> u32 {
    !raw(0xFFFF_FFFF, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        assert_eq!(standard(b"123456789"), 0xE306_9283);
        assert_eq!(standard(&[0u8; 32]), 0x8A91_36AA);
        assert_eq!(standard(b""), 0);
        // chained in pieces, the same
        assert_eq!(!raw(raw(!0, b"1234"), b"56789"), 0xE306_9283);
    }
}
