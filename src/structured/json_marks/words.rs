/// Two words that, with the length, tell apart all texts of at most 16 bytes.
pub(crate) fn words(bytes: &[u8]) -> (u64, u64) {
    match bytes.len() {
        0 => (0, 0),
        1..=3 => {
            let first = bytes.first().copied().unwrap_or(0) as u64;
            let middle = bytes.get(1).copied().unwrap_or(0) as u64;
            let last = bytes.last().copied().unwrap_or(0) as u64;
            // 1 to 3: first | middle << 8 | last << 16, and 0.
            (first | middle << 8 | last << 16, 0)
        }
        4..=7 => (
            bytes
                .first_chunk::<4>()
                .copied()
                .map_or(0, |bytes| u32::from_le_bytes(bytes) as u64),
            bytes
                .last_chunk::<4>()
                .copied()
                .map_or(0, |bytes| u32::from_le_bytes(bytes) as u64),
            // 4 to 7: the first and last 4 bytes, as u32.
        ),
        _ => (
            bytes
                .first_chunk::<8>()
                .copied()
                .map_or(0, u64::from_le_bytes),
            bytes
                .last_chunk::<8>()
                .copied()
                .map_or(0, u64::from_le_bytes),
            // 8 and more: the first and last 8 bytes (they overlap below 16).
        ),
    }
}
