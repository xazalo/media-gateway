//! Sanitización de imágenes antes de almacenarlas.
//!
//! El gateway recibe los bytes del proxy Nitro. Hasta ahora los guardaba tal
//! cual, de modo que EXIF/GPS, XMP, IPTC y comentarios viajaban al bucket y se
//! servían por las tres rutas de descarga y por la CDN. Aquí se eliminan esos
//! metadatos **sin re-encodear** la imagen: se descartan los segmentos/chunks
//! de metadatos y se conserva la orientación original en un APP1 mínimo, para
//! no girar las fotos del móvil.
//!
//! También se comprueba la firma real del fichero contra el MIME declarado:
//! el `Content-Type` del multipart es controlado por el cliente.

use bytes::Bytes;

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Comprueba los magic bytes del fichero contra el MIME declarado.
pub fn matches_magic(mime: &str, data: &[u8]) -> bool {
    match mime {
        "image/jpeg" => data.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/png" => data.starts_with(PNG_SIG),
        "image/webp" => data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP",
        "image/gif" => data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"),
        "video/mp4" | "video/x-m4v" | "video/quicktime" => {
            data.len() >= 12 && &data[4..8] == b"ftyp"
        }
        "video/webm" => data.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]),
        "video/ogg" => data.starts_with(b"OggS"),
        _ => false,
    }
}

/// Devuelve los bytes limpios o `None` si el formato no es válido/truncado.
/// Los vídeos no se transforman (solo se valida su firma en `matches_magic`).
pub fn strip_image_metadata(mime: &str, data: &[u8]) -> Option<Bytes> {
    let clean = match mime {
        "image/jpeg" => strip_jpeg(data)?,
        "image/png" => strip_png(data)?,
        "image/webp" => strip_webp(data)?,
        "image/gif" => strip_gif(data)?,
        _ => data.to_vec(),
    };
    Some(Bytes::from(clean))
}

/// Lee `Orientation` (0x0112) del IFD0 de un payload `Exif\0\0`.
/// Devuelve 1 (normal) cuando no hay EXIF, está corrupto o el valor no es 1..8.
fn read_orientation(payload: &[u8]) -> u16 {
    if payload.len() < 14 || !payload.starts_with(b"Exif\0\0") {
        return 1;
    }
    let tiff = &payload[6..];
    let le = tiff.starts_with(b"II");
    let be = tiff.starts_with(b"MM");
    if !le && !be {
        return 1;
    }
    let u16_at = |offset: usize| -> Option<u16> {
        let bytes = tiff.get(offset..offset + 2)?;
        Some(if le {
            u16::from_le_bytes([bytes[0], bytes[1]])
        } else {
            u16::from_be_bytes([bytes[0], bytes[1]])
        })
    };
    let u32_at = |offset: usize| -> Option<u32> {
        let bytes = tiff.get(offset..offset + 4)?;
        Some(if le {
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        })
    };
    if u16_at(2) != Some(42) {
        return 1;
    }
    let Some(ifd0) = u32_at(4).map(|v| v as usize) else {
        return 1;
    };
    let Some(count) = u16_at(ifd0).map(|v| v as usize) else {
        return 1;
    };
    if count > 512 {
        return 1;
    }
    for index in 0..count {
        let entry = ifd0 + 2 + index * 12;
        if u16_at(entry) == Some(0x0112)
            && u16_at(entry + 2) == Some(3)
            && u32_at(entry + 4) == Some(1)
        {
            return u16_at(entry + 8)
                .filter(|value| (1..=8).contains(value))
                .unwrap_or(1);
        }
    }
    1
}

/// APP1 EXIF mínimo con una sola entrada: Orientation. Al reconstruirlo desde
/// cero se descartan por completo los bytes del EXIF original (incluidos los
/// de GPS), no solo la referencia al IFD de GPS.
fn orientation_app1(orientation: u16) -> Vec<u8> {
    let mut segment = vec![0xFF, 0xE1, 0x00, 0x22];
    segment.extend_from_slice(b"Exif\0\0");
    // Cabecera TIFF little-endian: "II", 42, IFD0 en el offset 8.
    segment.extend_from_slice(&[b'I', b'I', 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00]);
    segment.extend_from_slice(&[0x01, 0x00]); // una entrada
    segment.extend_from_slice(&[0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00]);
    segment.extend_from_slice(&orientation.to_le_bytes());
    segment.extend_from_slice(&[0x00, 0x00]); // relleno del campo de valor
    segment.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // sin IFD siguiente
    segment
}

fn strip_jpeg(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 4 || !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..2]); // SOI
    let mut orientation = 1u16;
    let mut index = 2;

    while index < data.len() {
        if data[index] != 0xFF {
            return None;
        }
        while index < data.len() && data[index] == 0xFF {
            index += 1;
        }
        let marker = data.get(index).copied()?;
        index += 1;

        if marker == 0xD9 {
            out.extend_from_slice(&[0xFF, 0xD9]);
            break;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            out.extend_from_slice(&[0xFF, marker]);
            continue;
        }
        if index + 2 > data.len() {
            return None;
        }
        let length = u16::from_be_bytes([data[index], data[index + 1]]) as usize;
        if length < 2 || index + length > data.len() {
            return None;
        }
        let segment_end = index + length;
        let payload = &data[index + 2..segment_end];

        if marker == 0xDA {
            // SOS: el resto son datos entropy-coded; se copian literalmente.
            out.extend_from_slice(&[0xFF, marker]);
            out.extend_from_slice(&data[index..segment_end]);
            out.extend_from_slice(&data[segment_end..]);
            index = data.len();
            break;
        }

        // APP0 (JFIF), APP2 (ICC) y APP14 (Adobe) son necesarios para la
        // fidelidad de la imagen. El resto de APPn, APP1 (Exif/XMP) y COM
        // son metadatos y se descartan.
        let keep = match marker {
            0xE0 | 0xE2 | 0xEE => true,
            0xE1 => {
                if payload.starts_with(b"Exif\0\0") {
                    orientation = read_orientation(payload);
                }
                false
            }
            0xE3..=0xEF | 0xFE => false,
            _ => true,
        };
        if keep {
            out.extend_from_slice(&[0xFF, marker]);
            out.extend_from_slice(&data[index..segment_end]);
        }
        index = segment_end;
    }
    if index != data.len() && !out.ends_with(&[0xFF, 0xD9]) {
        return None;
    }

    // Se inserta tras APP0 si existe (orden habitual SOI → APP0 → APP1).
    let insert_at = if out.len() >= 6 && out[2] == 0xFF && out[3] == 0xE0 {
        let app0_len = u16::from_be_bytes([out[4], out[5]]) as usize;
        4 + app0_len
    } else {
        2
    };
    if insert_at > out.len() {
        return None;
    }
    let app1 = orientation_app1(orientation);
    out.splice(insert_at..insert_at, app1);
    Some(out)
}

fn strip_png(data: &[u8]) -> Option<Vec<u8>> {
    if !data.starts_with(PNG_SIG) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(PNG_SIG);
    let mut index = 8;
    while index + 8 <= data.len() {
        let length = u32::from_be_bytes(data[index..index + 4].try_into().ok()?) as usize;
        let kind = &data[index + 4..index + 8];
        let end = index.checked_add(12)?.checked_add(length)?;
        if end > data.len() {
            return None;
        }
        // eXIf, los chunks de texto y tIME son los que pueden contener datos
        // personales; los chunks de color se conservan para no alterar la imagen.
        let drop = matches!(kind, b"eXIf" | b"iTXt" | b"tEXt" | b"zTXt" | b"tIME");
        if !drop {
            out.extend_from_slice(&data[index..end]);
        }
        index = end;
        if kind == b"IEND" {
            return Some(out);
        }
    }
    None
}

fn strip_webp(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..12]);
    let mut index = 12;
    while index + 8 <= data.len() {
        let kind = &data[index..index + 4];
        let length = u32::from_le_bytes(data[index + 4..index + 8].try_into().ok()?) as usize;
        let end = index
            .checked_add(8)?
            .checked_add(length)?
            .checked_add(length % 2)?;
        if end > data.len() {
            return None;
        }
        if !matches!(kind, b"EXIF" | b"XMP ") {
            out.extend_from_slice(&data[index..end]);
        }
        index = end;
    }
    let riff_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Some(out)
}

/// Lee una cadena de sub-bloques GIF y devuelve el índice siguiente.
fn gif_subblocks_end(data: &[u8], mut index: usize) -> Option<usize> {
    loop {
        let size = *data.get(index)? as usize;
        index += 1;
        if size == 0 {
            return Some(index);
        }
        index = index.checked_add(size)?;
        if index > data.len() {
            return None;
        }
    }
}

fn strip_gif(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 13 || (!data.starts_with(b"GIF87a") && !data.starts_with(b"GIF89a")) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    // Cabecera (6) + Logical Screen Descriptor (7).
    out.extend_from_slice(&data[..13]);
    let mut index: usize = 13;
    let packed = data[10];
    if packed & 0x80 != 0 {
        let table_size = 3 * (1usize << ((packed & 0x07) as usize + 1));
        let end = index.checked_add(table_size)?;
        if end > data.len() {
            return None;
        }
        out.extend_from_slice(&data[index..end]);
        index = end;
    }
    while index < data.len() {
        match data[index] {
            0x3B => {
                out.extend_from_slice(&data[index..index + 1]);
                return Some(out);
            }
            0x21 => {
                let label = *data.get(index + 1)?;
                let end = gif_subblocks_end(data, index + 2)?;
                // Extensiones de comentario y de aplicación: metadatos.
                if label != 0xFE && label != 0xFF {
                    out.extend_from_slice(&data[index..end]);
                }
                index = end;
            }
            0x2C => {
                let descriptor_end = index.checked_add(10)?;
                if descriptor_end > data.len() {
                    return None;
                }
                let local_packed = data[index + 9];
                let mut cursor = descriptor_end;
                if local_packed & 0x80 != 0 {
                    let table_size = 3 * (1usize << ((local_packed & 0x07) as usize + 1));
                    cursor = cursor.checked_add(table_size)?;
                }
                // Código LZW mínimo + sub-bloques de datos de imagen.
                cursor = cursor.checked_add(1)?;
                let end = gif_subblocks_end(data, cursor)?;
                if end > data.len() {
                    return None;
                }
                out.extend_from_slice(&data[index..end]);
                index = end;
            }
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exif_app1_with_gps(orientation: u16) -> Vec<u8> {
        // EXIF mínimo: TIFF LE con IFD0 que apunta a un IFD GPS y lleva
        // Orientation, seguido de un IFD GPS con coordenadas reconocibles.
        let mut tiff = vec![b'I', b'I', 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00];
        tiff.extend_from_slice(&[0x02, 0x00]); // dos entradas
        tiff.extend_from_slice(&[0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00]);
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&[0x00, 0x00]);
        tiff.extend_from_slice(&[0x25, 0x88, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00]);
        tiff.extend_from_slice(&38u32.to_le_bytes()); // GPS IFD al final
        tiff.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // sin IFD siguiente
        tiff.extend_from_slice(&[0x01, 0x00]); // GPS IFD: 1 entrada
        tiff.extend_from_slice(&[0x02, 0x00, 0x05, 0x00, 0x03, 0x00, 0x00, 0x00]);
        tiff.extend_from_slice(&60u32.to_le_bytes());
        tiff.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        tiff.extend_from_slice(&[40u8, 1, 0, 0, 24u8, 1, 0, 0, 5u8, 1, 0, 0]); // 40°24'5"

        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(&tiff);
        let length = (payload.len() + 2) as u16;
        let mut segment = vec![0xFF, 0xE1];
        segment.extend_from_slice(&length.to_be_bytes());
        segment.extend_from_slice(&payload);
        segment
    }

    fn jpeg_with_exif(orientation: u16) -> Vec<u8> {
        let mut data = vec![0xFF, 0xD8];
        data.extend_from_slice(&exif_app1_with_gps(orientation));
        // APP13 (IPTC) y COM con datos reconocibles.
        data.extend_from_slice(&[0xFF, 0xED, 0x00, 0x06, b'I', b'P', b'T', b'C']);
        data.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x06, b'G', b'P', b'S', b'!']);
        // SOS + datos de imagen + EOI.
        data.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02]);
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0xFF, 0xD9]);
        data
    }

    #[test]
    fn magic_bytes_must_match_the_declared_mime() {
        assert!(matches_magic("image/jpeg", &[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(matches_magic("image/png", b"\x89PNG\r\n\x1a\nIHDR"));
        assert!(!matches_magic("image/jpeg", b"GIF89a......"));
        assert!(!matches_magic("image/png", &[0xFF, 0xD8, 0xFF]));
        assert!(!matches_magic("image/svg+xml", b"<svg></svg>"));
        assert!(matches_magic("video/mp4", b"\x00\x00\x00\x18ftypisom"));
    }

    #[test]
    fn jpeg_drops_exif_gps_iptc_and_comments_but_keeps_orientation() {
        let original = jpeg_with_exif(6);
        let clean = strip_image_metadata("image/jpeg", &original).expect("valid jpeg");

        assert!(!clean.windows(3).any(|w| w == b"GPS"));
        assert!(!clean.windows(4).any(|w| w == b"IPTC"));
        // Los bytes de las coordenadas del IFD GPS han desaparecido.
        assert!(!clean
            .windows(12)
            .any(|w| w == [40, 1, 0, 0, 24, 1, 0, 0, 5, 1, 0, 0]));
        // Queda un único APP1, reconstruido: única entrada Orientation = 6.
        assert_eq!(clean.windows(2).filter(|w| *w == [0xFF, 0xE1]).count(), 1);
        assert_eq!(read_orientation(&exif_app1_payload(&clean)), 6);
        assert!(clean.ends_with(&[0xFF, 0xD9]));
        assert!(clean.windows(3).any(|w| w == [0x01, 0x02, 0x03]));
    }

    #[test]
    fn jpeg_without_exif_gets_a_neutral_orientation() {
        let mut data = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0xAA, 0xFF, 0xD9];
        let clean = strip_image_metadata("image/jpeg", &data).expect("valid jpeg");
        assert_eq!(read_orientation(&exif_app1_payload(&clean)), 1);
        // Idempotente: una segunda pasada no añade otro APP1.
        let twice = strip_image_metadata("image/jpeg", &clean).expect("valid jpeg");
        assert_eq!(twice, clean);
        data.truncate(3);
        assert!(strip_image_metadata("image/jpeg", &data).is_none());
    }

    #[test]
    fn png_drops_text_and_exif_chunks_but_keeps_pixels() {
        let mut data = PNG_SIG.to_vec();
        for (kind, payload) in [
            (b"IHDR".as_slice(), vec![0u8; 13]),
            (b"tEXt".as_slice(), b"Author\0secreto".to_vec()),
            (b"eXIf".as_slice(), b"GPS-data".to_vec()),
            (b"IDAT".as_slice(), vec![1, 2, 3, 4]),
        ] {
            data.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            data.extend_from_slice(kind);
            data.extend_from_slice(&payload);
            data.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]); // CRC ficticio
        }
        data.extend_from_slice(&[0, 0, 0, 0]);
        data.extend_from_slice(b"IEND");
        data.extend_from_slice(&[0xAE, 0x42, 0x60, 0x82]);

        let clean = strip_image_metadata("image/png", &data).expect("valid png");
        assert!(!clean.windows(6).any(|w| w == b"secreto"));
        assert!(!clean.windows(4).any(|w| w == b"eXIf"));
        assert!(clean.windows(4).any(|w| w == b"IHDR"));
        assert!(clean.windows(4).any(|w| w == b"IDAT"));
        assert!(clean.ends_with(b"IEND\xAE\x42\x60\x82"));
    }

    #[test]
    fn webp_drops_exif_and_xmp_chunks_and_fixes_riff_size() {
        let mut data = b"RIFF".to_vec();
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(b"WEBP");
        for (kind, payload) in [
            (b"EXIF".as_slice(), b"gps-coords".to_vec()),
            (b"XMP ".as_slice(), b"<x:xmpmeta/>".to_vec()),
            (b"VP8 ".as_slice(), vec![1, 2, 3]),
        ] {
            data.extend_from_slice(kind);
            data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            data.extend_from_slice(&payload);
            if payload.len() % 2 == 1 {
                data.push(0);
            }
        }
        let clean = strip_image_metadata("image/webp", &data).expect("valid webp");
        assert!(!clean.windows(10).any(|w| w == b"gps-coords"));
        assert!(!clean.windows(4).any(|w| w == b"XMP "));
        assert!(clean.windows(4).any(|w| w == b"VP8 "));
        let declared = u32::from_le_bytes(clean[4..8].try_into().unwrap()) as usize;
        assert_eq!(declared + 8, clean.len());
    }

    #[test]
    fn gif_drops_comment_and_application_extensions() {
        let mut data = b"GIF89a".to_vec();
        data.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0]); // LSD sin tabla global
        data.extend_from_slice(&[0x21, 0xFE, 3, b'G', b'P', b'S', 0]); // comentario
        data.extend_from_slice(&[0x21, 0xF9, 4, 0, 0, 0, 0, 0]); // control gráfico (se conserva)
        data.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 1, 0, 0]);
        data.push(0x3B);
        let clean = strip_image_metadata("image/gif", &data).expect("valid gif");
        assert!(!clean.windows(3).any(|w| w == b"GPS"));
        assert!(clean.windows(2).any(|w| w == [0x21, 0xF9]));
        assert!(clean.ends_with(&[0x3B]));
    }

    fn exif_app1_payload(data: &[u8]) -> Vec<u8> {
        // Extrae el payload del primer APP1 (sin los 4 bytes de cabecera).
        let mut index = 2;
        while index + 4 <= data.len() {
            if data[index] != 0xFF {
                break;
            }
            let marker = data[index + 1];
            let length = u16::from_be_bytes([data[index + 2], data[index + 3]]) as usize;
            if marker == 0xE1 {
                return data[index + 4..index + 2 + length].to_vec();
            }
            if length < 2 {
                break;
            }
            index += 2 + length;
            if marker == 0xDA {
                break;
            }
        }
        Vec::new()
    }
}
