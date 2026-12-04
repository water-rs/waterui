//! X11 DPI sources and their precedence (`#1600`).

/// Parses `Xft.dpi` out of the root window's `RESOURCE_MANAGER` text.
pub fn resource_manager_xft_dpi(resource_manager: &str) -> Option<f64> {
    for line in resource_manager.lines() {
        let line = line.trim();
        if line.starts_with('!') || line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("xft.dpi") {
            return value.trim().parse::<f64>().ok().filter(|dpi| *dpi > 0.0);
        }
    }
    None
}

/// Parses `Xft/DPI` out of the binary `_XSETTINGS_SETTINGS` property.
///
/// XSETTINGS records are four-byte aligned. The record header is one type
/// byte, one unused byte, and a two-byte name length; `last-change-serial`
/// follows the padded name, then the typed value. The byte-order byte uses
/// the X11 convention: 0 is MSB-first and 1 is LSB-first.
pub fn xsettings_xft_dpi(settings: &[u8]) -> Option<f64> {
    fn read16(data: &[u8], little_endian: bool) -> Option<u16> {
        let raw: [u8; 2] = data.try_into().ok()?;
        Some(if little_endian {
            u16::from_le_bytes(raw)
        } else {
            u16::from_be_bytes(raw)
        })
    }
    fn read32(data: &[u8], little_endian: bool) -> Option<u32> {
        let raw: [u8; 4] = data.try_into().ok()?;
        Some(if little_endian {
            u32::from_le_bytes(raw)
        } else {
            u32::from_be_bytes(raw)
        })
    }
    if settings.len() < 12 {
        return None;
    }
    let little_endian = match settings[0] {
        0 => false,
        1 => true,
        _ => return None,
    };
    let count = read32(settings.get(8..12)?, little_endian)? as usize;
    let mut offset = 12usize;
    for _ in 0..count {
        let record = settings.get(offset..)?;
        let setting_type = *record.first()?;
        let name_len = read16(record.get(2..4)?, little_endian)? as usize;
        let name_start = 4usize;
        let name_end = name_start.checked_add(name_len)?;
        let name = std::str::from_utf8(record.get(name_start..name_end)?).ok()?;
        let serial_start = name_start + name_len.div_ceil(4) * 4;
        let value_start = serial_start.checked_add(4)?;
        let (consumed, dpi) = match setting_type {
            // Integer.
            0 => {
                let end = value_start.checked_add(4)?;
                let value = read32(record.get(value_start..end)?, little_endian)?.cast_signed();
                (
                    end,
                    (name == "Xft/DPI" && value > 0).then_some(f64::from(value)),
                )
            }
            // String: a four-byte length followed by padded bytes.
            1 => {
                let len_end = value_start.checked_add(4)?;
                let len = read32(record.get(value_start..len_end)?, little_endian)? as usize;
                let end = len_end.checked_add(len.div_ceil(4) * 4)?;
                (end, None)
            }
            // RGBA color, four signed sixteen-bit channels.
            2 => (value_start.checked_add(8)?, None),
            _ => return None,
        };
        if record.len() < consumed {
            return None;
        }
        if let Some(dpi) = dpi {
            return Some(dpi);
        }
        offset = offset.checked_add(consumed)?;
    }
    None
}

/// Scale factor selected by the X11 precedence rules: the xsettings daemon's
/// `Xft/DPI` wins when present, otherwise `Xft.dpi` in `RESOURCE_MANAGER`,
/// otherwise 96 DPI.
pub fn scale_factor(resource_manager: Option<&str>, xsettings: Option<&[u8]>) -> f64 {
    if let Some(settings) = xsettings
        && let Some(dpi) = xsettings_xft_dpi(settings)
    {
        return dpi / 96.0;
    }
    resource_manager
        .and_then(resource_manager_xft_dpi)
        .map_or(1.0, |dpi| dpi / 96.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xft_dpi_from_resource_manager() {
        assert_eq!(resource_manager_xft_dpi("Xft.dpi: 192"), Some(192.0));
        assert_eq!(
            resource_manager_xft_dpi("! comment\nXft.antialias: 1\nXft.dpi:\t144.0\n"),
            Some(144.0)
        );
        assert_eq!(resource_manager_xft_dpi("Xft.dpi: 0"), None);
        assert_eq!(resource_manager_xft_dpi("Xft.antialias: 1"), None);
    }

    fn xsettings_integer(name: &str, value: i32) -> Vec<u8> {
        let mut out = vec![1, 0, 0, 0];
        out.extend(0u32.to_le_bytes());
        out.extend(1u32.to_le_bytes());
        out.push(0);
        out.push(0);
        out.extend(u16::try_from(name.len()).unwrap_or(u16::MAX).to_le_bytes());
        out.extend(name.as_bytes());
        out.resize(12 + 4 + name.len().div_ceil(4) * 4, 0);
        out.extend(0u32.to_le_bytes());
        out.extend(value.to_le_bytes());
        out
    }

    #[test]
    fn parses_xsettings_xft_dpi() {
        let settings = xsettings_integer("Xft/DPI", 192);
        assert_eq!(xsettings_xft_dpi(&settings), Some(192.0));
    }

    #[test]
    fn xsettings_takes_precedence_over_resource_manager() {
        let settings = xsettings_integer("Xft/DPI", 144);
        assert_eq!(
            scale_factor(Some("Xft.dpi: 96"), Some(&settings)),
            1.5,
            "xsettings wins even when RESOURCE_MANAGER disagrees"
        );
        assert_eq!(scale_factor(Some("Xft.dpi: 192"), None), 2.0);
        assert_eq!(scale_factor(None, None), 1.0);
    }
}
