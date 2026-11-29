//! Shared H.264 bitstream helpers: Annex-B start-code scanning, AVCC
//! length-prefix conversion, and NAL unit classification.
//!
//! WebRTC (RFC 6184 / str0m) exchanges H.264 access units in Annex-B format
//! (`00 00 00 01` start codes), while Apple VideoToolbox uses AVCC (4-byte
//! big-endian length prefixes) with out-of-band SPS/PPS parameter sets.

/// H.264 NAL unit types we care about for framing and keyframes.
pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SEI: u8 = 6;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;

/// Four-byte Annex-B start code.
pub const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Extract the 5-bit NAL unit type from the first byte of a NAL unit.
#[inline]
pub fn nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| b & 0x1F)
}

/// Iterate over raw NAL unit payloads (without start codes) in an Annex-B
/// bitstream. Handles both 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`)
/// start codes.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = data.len();
    let mut i = 0;

    // Find start of first NAL unit.
    let mut nal_start: Option<usize> = None;
    while i + 2 < len {
        let sc_len = if i + 3 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            4
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            i += 1;
            continue;
        };

        if let Some(start) = nal_start {
            // Trim trailing zero bytes that may belong to a 4-byte start code.
            let mut end = i;
            while end > start && data[end - 1] == 0 {
                end -= 1;
            }
            if end > start {
                nals.push(&data[start..end]);
            }
        }
        i += sc_len;
        nal_start = Some(i);
    }

    if let Some(start) = nal_start
        && start < len
    {
        nals.push(&data[start..len]);
    }
    nals
}

/// Iterate over raw NAL unit payloads in an AVCC buffer (length-prefixed with
/// `nal_length_size` big-endian bytes, typically 4).
pub fn split_avcc(data: &[u8], nal_length_size: usize) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    if !(1..=4).contains(&nal_length_size) {
        return nals;
    }
    let mut i = 0;
    while i + nal_length_size <= data.len() {
        let mut nal_len: usize = 0;
        for b in &data[i..i + nal_length_size] {
            nal_len = (nal_len << 8) | (*b as usize);
        }
        i += nal_length_size;
        if nal_len == 0 || i + nal_len > data.len() {
            break;
        }
        nals.push(&data[i..i + nal_len]);
        i += nal_len;
    }
    nals
}

/// Append a single NAL unit to `dst` with a 4-byte Annex-B start code.
pub fn push_annex_b_nal(dst: &mut Vec<u8>, nal: &[u8]) {
    dst.extend_from_slice(&START_CODE);
    dst.extend_from_slice(nal);
}

/// Convert a list of raw NAL units to 4-byte length-prefixed AVCC bytes.
pub fn nals_to_avcc(nals: &[&[u8]]) -> Vec<u8> {
    let total: usize = nals.iter().map(|n| 4 + n.len()).sum();
    let mut out = Vec::with_capacity(total);
    for nal in nals {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

/// True if an Annex-B access unit contains an IDR slice NAL (type 5).
pub fn is_annex_b_keyframe(data: &[u8]) -> bool {
    split_annex_b(data).into_iter().any(|nal| nal_type(nal) == Some(NAL_IDR))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_splits_3_and_4_byte_start_codes() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e]); // SPS (type 7)
        buf.extend_from_slice(&[0, 0, 1, 0x68, 0xce, 0x3c, 0x80]); // PPS (type 8)
        buf.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]); // IDR (type 5)

        let nals = split_annex_b(&buf);
        assert_eq!(nals.len(), 3);
        assert_eq!(nal_type(nals[0]), Some(NAL_SPS));
        assert_eq!(nal_type(nals[1]), Some(NAL_PPS));
        assert_eq!(nal_type(nals[2]), Some(NAL_IDR));
        assert!(is_annex_b_keyframe(&buf));
    }

    #[test]
    fn avcc_roundtrip() {
        let sps: &[u8] = &[0x67, 0x42, 0x00, 0x1e];
        let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];
        let avcc = nals_to_avcc(&[sps, idr]);
        let parsed = split_avcc(&avcc, 4);
        assert_eq!(parsed, vec![sps, idr]);
    }
}
