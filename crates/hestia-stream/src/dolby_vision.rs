//! HEVC Profile 8.1 startup data for a Dolby Vision decoder.

/// Lowest Dolby Vision level that covers this stream mode, through UHD120.
pub fn level(width: u32, height: u32, fps: u32) -> Option<u8> {
    if width == 0 || height == 0 || fps == 0 {
        return None;
    }
    let rate = u64::from(width)
        .checked_mul(u64::from(height))?
        .checked_mul(u64::from(fps))?;
    // Dolby Vision profiles and levels, maximum decoded width and pixel rate.
    const LEVELS: [(u32, u64); 10] = [
        (1280, 22_118_400),
        (1280, 27_648_000),
        (1920, 49_766_400),
        (2560, 62_208_000),
        (3840, 124_416_000),
        (3840, 199_065_600),
        (3840, 248_832_000),
        (3840, 398_131_200),
        (3840, 497_664_000),
        (3840, 995_328_000),
    ];
    let index = LEVELS.iter().position(|&(w, r)| width <= w && rate <= r)?;
    Some(index as u8 + 1)
}

fn nal_units(unit: &[u8]) -> impl Iterator<Item = (&[u8], u8)> {
    let mut data = unit;
    let start = |s: &[u8]| s.windows(3).position(|b| b == [0, 0, 1]);
    let mut next = start(data);
    std::iter::from_fn(move || {
        while let Some(offset) = next {
            data = &data[offset + 3..];
            next = start(data);
            let mut end = next.unwrap_or(data.len());
            while end > 2 && data[end - 1] == 0 {
                end -= 1;
            }
            let nal = &data[..end];
            if nal.len() >= 3 && nal[0] & 0x81 == 0 && nal[1] & 0xf8 == 0 && nal[1] & 7 != 0 {
                return Some((nal, nal[0] >> 1));
            }
        }
        None
    })
}

/// Whether this access unit carries a single-layer Dolby Vision RPU.
pub fn has_rpu(unit: &[u8]) -> bool {
    nal_units(unit).any(|(nal, kind)| kind == 62 && nal.len() >= 8 && nal[2] == 0x19)
}

/// Concatenate the base-layer parameter sets of a Profile 8.1 startup picture.
pub fn parameter_sets(unit: &[u8]) -> Option<Vec<u8>> {
    let mut headers = [None; 3];
    let mut rpu = false;
    let mut irap = false;
    for (nal, kind) in nal_units(unit) {
        match kind {
            32..=34 => headers[usize::from(kind - 32)] = Some(nal),
            16..=21 => irap |= nal[2] & 0x80 != 0,
            62 => rpu |= nal.len() >= 8 && nal[2] == 0x19,
            _ => {}
        }
    }
    if !rpu || !irap {
        return None;
    }
    let mut csd = Vec::new();
    for nal in headers {
        csd.extend_from_slice(&[0, 0, 0, 1]);
        csd.extend_from_slice(nal?);
    }
    Some(csd)
}

/// Dolby Vision decoder configuration record used by Android as csd-2.
pub fn configuration_record(level: u8) -> [u8; 24] {
    let mut bytes = [0; 24];
    bytes[..5].copy_from_slice(&[1, 0, (8 << 1) | (level >> 5), (level << 3) | 5, 0x10]);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_profile_81_level_and_encodes_decoder_record() {
        assert_eq!(level(1920, 1080, 60), Some(5));
        assert_eq!(level(2992, 1344, 60), Some(7));
        assert_eq!(level(3840, 2160, 60), Some(9));
        assert_eq!(level(7680, 4320, 60), None);
        assert_eq!(level(u32::MAX, u32::MAX, u32::MAX), None);
        assert_eq!(&configuration_record(9)[..5], &[1, 0, 16, 77, 16]);
    }

    #[test]
    fn extracts_base_headers_only_from_an_idr_with_an_rpu() {
        let mut unit = vec![
            0, 0, 0, 1, 64, 1, 0x80, // VPS
            0, 0, 1, 66, 1, 0x80, // SPS
            0, 0, 1, 68, 1, 0x80, // PPS
            0, 0, 0, 1, 38, 1, 0x80, // IDR
        ];
        assert!(!has_rpu(&unit));
        assert!(parameter_sets(&unit).is_none());
        unit.extend([0, 0, 1, 124, 1, 0x19, 8, 9, 8, 0x40, 0x80]);
        assert!(has_rpu(&unit));
        assert_eq!(
            parameter_sets(&unit).unwrap(),
            [
                0, 0, 0, 1, 64, 1, 0x80, 0, 0, 0, 1, 66, 1, 0x80, 0, 0, 0, 1, 68, 1, 0x80
            ]
        );
        unit[23] = 2;
        assert!(parameter_sets(&unit).is_none());
    }
}
