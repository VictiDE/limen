//! What a monitor says about itself in its EDID: make, model and serial
//! number, for `limen_output_v1.identity` (so a window manager can know a
//! monitor that comes back, also on another connector).
//!
//! Only the base block is read:
//! - make: the three-letter PNP manufacturer ID (`DEL`, `GSM`, `SAM`, …),
//!   bytes 8–9;
//! - model: the display product name descriptor (tag 0xFC), else the
//!   product code (bytes 10–11) in hex;
//! - serial number: the serial number descriptor (tag 0xFF), else the
//!   numeric serial (bytes 12–15) if it is not 0.

/// Make, model and serial number; `None` for what the EDID does not say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub make: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
}

const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];

/// Reads the identity from an EDID blob; `None` if it is not an EDID.
pub fn parse(edid: &[u8]) -> Option<Identity> {
    if edid.len() < 128 || edid[..8] != HEADER {
        return None;
    }
    let pnp = u16::from_be_bytes([edid[8], edid[9]]);
    let letter = |shift: u16| {
        let v = ((pnp >> shift) & 0x1f) as u8;
        (1..=26).contains(&v).then(|| char::from(b'@' + v))
    };
    let make: Option<String> = [letter(10), letter(5), letter(0)].into_iter().collect();
    let product = u16::from_le_bytes([edid[10], edid[11]]);
    let number = u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]);

    let mut name = None;
    let mut serial = None;
    for d in edid[54..126].as_chunks::<18>().0 {
        if d[..3] != [0, 0, 0] {
            continue; // a detailed timing, not a descriptor
        }
        let text = descriptor_text(&d[5..18]);
        match d[3] {
            0xfc => name = name.or(text),
            0xff => serial = serial.or(text),
            _ => {}
        }
    }
    Some(Identity {
        make,
        model: name.or_else(|| Some(format!("{product:04X}"))),
        serial: serial.or_else(|| (number != 0).then(|| number.to_string())),
    })
}

/// A descriptor's text: up to a line feed, padding trimmed.
fn descriptor_text(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|b| *b == 0x0a).unwrap_or(bytes.len());
    let text: String = bytes[..end]
        .iter()
        .filter(|b| b.is_ascii_graphic() || **b == b' ')
        .map(|b| char::from(*b))
        .collect();
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A base block with the given PNP id, product code, numeric serial and
    /// descriptors (tag, text).
    fn edid(pnp: &str, product: u16, number: u32, descriptors: &[(u8, &str)]) -> Vec<u8> {
        let mut e = vec![0u8; 128];
        e[..8].copy_from_slice(&HEADER);
        let c: Vec<u16> = pnp.bytes().map(|b| u16::from(b - b'@')).collect();
        e[8..10].copy_from_slice(&((c[0] << 10) | (c[1] << 5) | c[2]).to_be_bytes());
        e[10..12].copy_from_slice(&product.to_le_bytes());
        e[12..16].copy_from_slice(&number.to_le_bytes());
        // The first descriptor slot holds a detailed timing.
        e[54] = 0x01;
        e[55] = 0x1d;
        for (i, (tag, text)) in descriptors.iter().enumerate() {
            let d = &mut e[72 + 18 * i..90 + 18 * i];
            d[3] = *tag;
            let mut t = text.as_bytes().to_vec();
            t.push(0x0a);
            t.resize(13, b' ');
            d[5..18].copy_from_slice(&t);
        }
        e
    }

    #[test]
    fn reads_make_name_and_serial_descriptors() {
        let id = parse(&edid(
            "DEL",
            0x4321,
            1234,
            &[(0xff, "SN1234567"), (0xfc, "DELL U2723QE")],
        ))
        .unwrap();
        assert_eq!(
            id,
            Identity {
                make: Some("DEL".into()),
                model: Some("DELL U2723QE".into()),
                serial: Some("SN1234567".into()),
            }
        );
    }

    #[test]
    fn falls_back_to_the_product_code_and_numeric_serial() {
        let id = parse(&edid("GSM", 0x5b09, 0x0101_0101, &[])).unwrap();
        assert_eq!(id.make.as_deref(), Some("GSM"));
        assert_eq!(id.model.as_deref(), Some("5B09"));
        assert_eq!(id.serial.as_deref(), Some("16843009"));
        // No serial at all.
        assert_eq!(parse(&edid("SAM", 1, 0, &[])).unwrap().serial, None);
    }

    #[test]
    fn rejects_what_is_not_an_edid() {
        assert_eq!(parse(&[0; 128]), None);
        assert_eq!(parse(&HEADER), None);
    }
}
