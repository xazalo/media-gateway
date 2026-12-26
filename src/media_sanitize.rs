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

const MAX_DIMENSION: u32 = 16384;
const MAX_PIXELS: u64 = 40_000_000;
fn valid_dimensions(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_DIMENSION
        && height <= MAX_DIMENSION
        && u64::from(width) * u64::from(height) <= MAX_PIXELS
}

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
        _ => return None,
    };
    Some(Bytes::from(clean))
}

/// Lee `Orientation` (0x0112) del IFD0 de un EXIF, con o sin prefijo `Exif\0\0`
/// (JPEG lo lleva; PNG y WebP guardan el TIFF directamente).
/// Devuelve 1 (normal) cuando no hay EXIF, está corrupto o el valor no es 1..8.
fn read_orientation(payload: &[u8]) -> u16 {
    let tiff = payload.strip_prefix(b"Exif\0\0").unwrap_or(payload);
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
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut out = vec![0xFF, 0xD8];
    let mut orientation = 1;
    let mut index = 2;
    let mut saw_frame = false;
    let mut saw_scan = false;
    loop {
        if *data.get(index)? != 0xFF {
            return None;
        }
        while data.get(index) == Some(&0xFF) {
            index += 1;
        }
        let marker = *data.get(index)?;
        index += 1;
        if marker == 0xD9 {
            if !saw_frame || !saw_scan {
                return None;
            }
            out.extend_from_slice(&[0xFF, 0xD9]);
            // Deliberately discard everything after EOI.
            let pos = if out.get(2..4) == Some(&[0xFF, 0xE0][..]) {
                4 + u16::from_be_bytes(out.get(4..6)?.try_into().ok()?) as usize
            } else {
                2
            };
            out.splice(pos..pos, orientation_app1(orientation));
            return Some(out);
        }
        if matches!(marker, 0x00 | 0xD8 | 0xD0..=0xD7) {
            return None;
        }
        if marker == 0x01 {
            out.extend_from_slice(&[0xFF, marker]);
            continue;
        }
        let length = u16::from_be_bytes(data.get(index..index + 2)?.try_into().ok()?) as usize;
        if length < 2 {
            return None;
        }
        let end = index.checked_add(length)?;
        let payload = data.get(index + 2..end)?;
        if matches!(marker,0xC0..=0xC3|0xC5..=0xC7|0xC9..=0xCB|0xCD..=0xCF) {
            if payload.len() < 6 {
                return None;
            }
            let h = u16::from_be_bytes(payload[1..3].try_into().ok()?) as u32;
            let w = u16::from_be_bytes(payload[3..5].try_into().ok()?) as u32;
            if !valid_dimensions(w, h)
                || payload[5] == 0
                || payload.len() != 6 + 3 * payload[5] as usize
            {
                return None;
            }
            saw_frame = true;
        }
        // Preserve only recognised colour-related APP segments. JFIF thumbnails
        // are stripped; ICC profiles remain for fidelity (not a privacy proof).
        match marker {
            0xE0 if payload.starts_with(b"JFIF\0") && payload.len() >= 14 => {
                out.extend_from_slice(&[0xFF, 0xE0, 0, 16]);
                out.extend_from_slice(&payload[..12]);
                out.extend_from_slice(&[0, 0]);
            }
            0xE1 => {
                if payload.starts_with(b"Exif\0\0") {
                    orientation = read_orientation(payload);
                }
            }
            0xE2 if payload.starts_with(b"ICC_PROFILE\0") && payload.len() >= 14 => {
                out.extend_from_slice(&[0xFF, marker]);
                out.extend_from_slice(&data[index..end]);
            }
            0xEE if payload.starts_with(b"Adobe") && payload.len() == 12 => {
                out.extend_from_slice(&[0xFF, marker]);
                out.extend_from_slice(&data[index..end]);
            }
            0xE0..=0xEF | 0xFE => {}
            _ => {
                out.extend_from_slice(&[0xFF, marker]);
                out.extend_from_slice(&data[index..end]);
            }
        }
        index = end;
        if marker == 0xDA {
            if !saw_frame
                || payload.len() < 4
                || payload[0] == 0
                || payload.len() != 4 + 2 * payload[0] as usize
            {
                return None;
            }
            saw_scan = true;
            let scan_start = index;
            // Scan entropy-coded bytes, respecting stuffed FF00 and restart
            // markers. Return to the marker parser for progressive scans/APPn.
            loop {
                if *data.get(index)? != 0xFF {
                    index += 1;
                    continue;
                }
                let mut next = index + 1;
                while data.get(next) == Some(&0xFF) {
                    next += 1;
                }
                match *data.get(next)? {
                    0x00 | 0xD0..=0xD7 => index = next + 1,
                    _ => break,
                }
            }
            if index == scan_start {
                return None;
            }
            out.extend_from_slice(&data[scan_start..index]);
        }
    }
}

fn strip_png(data: &[u8]) -> Option<Vec<u8>> {
    if !data.starts_with(PNG_SIG) {
        return None;
    }
    let mut out = PNG_SIG.to_vec();
    let mut index = 8;
    let mut saw_idat = false;
    let mut saw_ihdr = false;
    let mut idat_closed = false;
    let mut orientation = 1;
    while index < data.len() {
        let length = u32::from_be_bytes(data.get(index..index + 4)?.try_into().ok()?) as usize;
        let kind = data.get(index + 4..index + 8)?;
        let end = index.checked_add(12)?.checked_add(length)?;
        let payload = data.get(index + 8..end.checked_sub(4)?)?;
        let crc = u32::from_be_bytes(data.get(end - 4..end)?.try_into().ok()?);
        if crc32fast::hash(data.get(index + 4..end - 4)?) != crc {
            return None;
        }
        if !saw_ihdr && kind != b"IHDR" {
            return None;
        }
        if saw_idat && kind != b"IDAT" {
            idat_closed = true;
        }
        match kind {
            b"IHDR" => {
                if saw_ihdr || length != 13 {
                    return None;
                }
                let w = u32::from_be_bytes(payload[0..4].try_into().ok()?);
                let h = u32::from_be_bytes(payload[4..8].try_into().ok()?);
                if !valid_dimensions(w, h)
                    || payload[10] != 0
                    || payload[11] != 0
                    || payload[12] > 1
                {
                    return None;
                }
                let valid_depth = match payload[9] {
                    0 => matches!(payload[8], 1 | 2 | 4 | 8 | 16),
                    2 | 4 | 6 => matches!(payload[8], 8 | 16),
                    3 => matches!(payload[8], 1 | 2 | 4 | 8),
                    _ => false,
                };
                if !valid_depth {
                    return None;
                }
                saw_ihdr = true;
            }
            b"IDAT" => {
                if idat_closed {
                    return None;
                }
                saw_idat = true;
            }
            b"IEND" => {
                if length != 0 || !saw_idat {
                    return None;
                }
                out.extend_from_slice(data.get(index..end)?);
                if orientation != 1 {
                    // Justo tras IHDR (firma 8 + chunk 25), solo la orientación.
                    let mut chunk = b"eXIf".to_vec();
                    chunk.extend_from_slice(&orientation_app1(orientation)[10..]);
                    let crc = crc32fast::hash(&chunk);
                    let length = (chunk.len() - 4) as u32;
                    let bytes = length.to_be_bytes().into_iter().chain(chunk);
                    out.splice(33..33, bytes.chain(crc.to_be_bytes()));
                }
                return Some(out); // discard trailing bytes
            }
            b"eXIf" => {
                orientation = read_orientation(payload);
                index = end;
                continue;
            }
            // Preserve image-critical, colour and APNG animation chunks.
            b"PLTE" | b"tRNS" | b"gAMA" | b"cHRM" | b"sRGB" | b"iCCP" | b"sBIT" | b"bKGD"
            | b"pHYs" | b"acTL" | b"fcTL" | b"fdAT" => {}
            _ => {
                // Reject unknown critical chunks; drop unknown ancillary metadata.
                if !kind[0].is_ascii_lowercase() {
                    return None;
                }
                index = end;
                continue;
            }
        }
        out.extend_from_slice(data.get(index..end)?);
        index = end;
    }
    None
}

fn le24(data: &[u8]) -> u32 {
    u32::from(data[0]) | u32::from(data[1]) << 8 | u32::from(data[2]) << 16
}
fn webp_dimensions(kind: &[u8], payload: &[u8]) -> Option<(u32, u32)> {
    match kind {
        b"VP8 "
            if payload.len() >= 10 && payload[0] & 1 == 0 && payload[3..6] == [0x9d, 1, 0x2a] =>
        {
            Some((
                u32::from(u16::from_le_bytes(payload[6..8].try_into().ok()?) & 0x3fff),
                u32::from(u16::from_le_bytes(payload[8..10].try_into().ok()?) & 0x3fff),
            ))
        }
        b"VP8L" if payload.len() >= 5 && payload[0] == 0x2f => {
            let bits = u32::from_le_bytes(payload[1..5].try_into().ok()?);
            if bits >> 29 != 0 {
                return None;
            }
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        _ => None,
    }
}
fn strip_webp(data: &[u8]) -> Option<Vec<u8>> {
    if !matches_magic("image/webp", data) {
        return None;
    }
    let declared = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    if declared.checked_add(8)? != data.len() {
        return None;
    }
    let mut out = data[..12].to_vec();
    let mut index = 12;
    let mut vp8x = None;
    let mut orientation = 1;
    let mut saw_image = false;
    let mut canvas = None;
    let mut frames = 0;
    while index < data.len() {
        let kind = data.get(index..index + 4)?;
        let length = u32::from_le_bytes(data.get(index + 4..index + 8)?.try_into().ok()?) as usize;
        let end = index
            .checked_add(8)?
            .checked_add(length)?
            .checked_add(length % 2)?;
        let payload = data.get(index + 8..index + 8 + length)?;
        if end > data.len() {
            return None;
        }
        match kind {
            b"VP8X" => {
                if index != 12 || length != 10 {
                    return None;
                }
                let w = le24(&payload[4..7]) + 1;
                let h = le24(&payload[7..10]) + 1;
                if !valid_dimensions(w, h) {
                    return None;
                }
                canvas = Some((w, h));
                vp8x = Some(out.len() + 8);
            }
            b"EXIF" => {
                orientation = read_orientation(payload);
                index = end;
                continue;
            }
            b"VP8 " | b"VP8L" => {
                let (w, h) = webp_dimensions(kind, payload)?;
                if !valid_dimensions(w, h)
                    || saw_image
                    || frames > 0
                    || canvas.is_some_and(|c| c != (w, h))
                {
                    return None;
                }
                saw_image = true;
            }
            b"ANMF" => {
                if length < 16 || saw_image {
                    return None;
                }
                let (cw, ch) = canvas?;
                let (x, y) = (2 * le24(&payload[0..3]), 2 * le24(&payload[3..6]));
                let (w, h) = (le24(&payload[6..9]) + 1, le24(&payload[9..12]) + 1);
                if !valid_dimensions(w, h) || x + w > cw || y + h > ch {
                    return None;
                }
                // Frame payload is itself a chunk list; only ALPH/VP8/VP8L.
                let mut pos = 16;
                let mut found = false;
                while pos < length {
                    let k = payload.get(pos..pos + 4)?;
                    let n = u32::from_le_bytes(payload.get(pos + 4..pos + 8)?.try_into().ok()?)
                        as usize;
                    let stop = pos.checked_add(8)?.checked_add(n)?.checked_add(n % 2)?;
                    if stop > length {
                        return None;
                    }
                    match k {
                        b"ALPH" if !found => {}
                        b"VP8 " | b"VP8L" if !found => {
                            if webp_dimensions(k, payload.get(pos + 8..pos + 8 + n)?)? != (w, h) {
                                return None;
                            }
                            found = true;
                        }
                        _ => return None,
                    }
                    pos = stop;
                }
                if !found {
                    return None;
                }
                frames += 1;
                if frames > 1000 {
                    return None;
                }
            }
            b"ANIM" if length == 6 => {}
            b"ICCP" | b"ALPH" => {}
            _ => {
                index = end;
                continue;
            }
        }
        out.extend_from_slice(&data[index..end]);
        if length % 2 == 1 {
            *out.last_mut()? = 0;
        }
        index = end;
    }
    if !saw_image && frames == 0 {
        return None;
    }
    if let Some(flag) = vp8x {
        out[flag] &= !0x0c; // clear EXIF and XMP flags
        if orientation != 1 {
            // Recreate only orientation in a TIFF EXIF payload, no GPS or XMP.
            let app1 = orientation_app1(orientation);
            let tiff = &app1[10..];
            out.extend_from_slice(b"EXIF");
            out.extend_from_slice(&(tiff.len() as u32).to_le_bytes());
            out.extend_from_slice(tiff);
            if tiff.len() % 2 == 1 {
                out.push(0);
            }
            out[flag] |= 0x08;
        }
    } else if orientation != 1 {
        return None;
    }
    let riff_size = u32::try_from(out.len() - 8).ok()?;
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
    let width = u16::from_le_bytes(data[6..8].try_into().ok()?) as u32;
    let height = u16::from_le_bytes(data[8..10].try_into().ok()?) as u32;
    if !valid_dimensions(width, height) {
        return None;
    }
    let mut frames = 0;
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
                if frames == 0 {
                    return None;
                }
                out.extend_from_slice(&data[index..index + 1]);
                return Some(out);
            }
            0x21 => {
                let label = *data.get(index + 1)?;
                let end = gif_subblocks_end(data, index + 2)?;
                // Keep graphic control and exactly the standard loop extension;
                // drop comments, plain text, and unknown application data.
                let loop_ext = label == 0xFF
                    && end - index == 19
                    && data[index + 2] == 11
                    && matches!(
                        &data[index + 3..index + 14],
                        b"NETSCAPE2.0" | b"ANIMEXTS1.0"
                    )
                    && data[index + 14] == 3
                    && data[index + 15] == 1
                    && data[index + 18] == 0;
                if (label == 0xF9 && end - index == 8 && data[index + 2] == 4) || loop_ext {
                    out.extend_from_slice(&data[index..end]);
                }
                index = end;
            }
            0x2C => {
                let descriptor_end = index.checked_add(10)?;
                if descriptor_end > data.len() {
                    return None;
                }
                let x = u16::from_le_bytes(data[index + 1..index + 3].try_into().ok()?) as u32;
                let y = u16::from_le_bytes(data[index + 3..index + 5].try_into().ok()?) as u32;
                let w = u16::from_le_bytes(data[index + 5..index + 7].try_into().ok()?) as u32;
                let h = u16::from_le_bytes(data[index + 7..index + 9].try_into().ok()?) as u32;
                if !valid_dimensions(w, h) || x + w > width || y + h > height {
                    return None;
                }
                frames += 1;
                if frames > 1000 {
                    return None;
                }
                let local_packed = data[index + 9];
                let mut cursor = descriptor_end;
                if local_packed & 0x80 != 0 {
                    let table_size = 3 * (1usize << ((local_packed & 0x07) as usize + 1));
                    cursor = cursor.checked_add(table_size)?;
                }
                // Código LZW mínimo + sub-bloques de datos de imagen.
                if !(2..=8).contains(data.get(cursor)?) {
                    return None;
                }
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
    // Muchos GIF reales acaban sin trailer y los navegadores los muestran. Si
    // el último bloque está completo se añade; cortado a medias ya dio `None`.
    if frames == 0 {
        return None;
    }
    out.push(0x3B);
    Some(out)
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
        data.extend_from_slice(&[0xff, 0xc0, 0, 11, 8, 0, 1, 0, 1, 1, 1, 0x11, 0]);
        data.extend_from_slice(&[0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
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
        let mut data = vec![
            0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 1, 0, 1, 1, 1, 0x11, 0, 0xff, 0xda, 0, 8, 1, 1, 0,
            0, 63, 0, 0xaa, 0xff, 0xd9,
        ];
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
            (
                b"IHDR".as_slice(),
                vec![0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0],
            ),
            (b"tEXt".as_slice(), b"Author\0secreto".to_vec()),
            (b"eXIf".as_slice(), b"GPS-data".to_vec()),
            (b"IDAT".as_slice(), vec![1, 2, 3, 4]),
        ] {
            data.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            data.extend_from_slice(kind);
            data.extend_from_slice(&payload);
            let crc = crc32fast::hash(&data[data.len() - payload.len() - 4..]);
            data.extend_from_slice(&crc.to_be_bytes());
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
    fn png_keeps_only_the_orientation_of_its_exif() {
        let app1 = exif_app1_with_gps(6);
        let mut data = PNG_SIG.to_vec();
        for (kind, payload) in [
            (b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0][..]),
            (b"IDAT", &[1, 2, 3, 4][..]),
            (b"eXIf", &app1[10..]), // también es válido después de IDAT
            (b"IEND", &[][..]),
        ] {
            let mut chunk = kind.to_vec();
            chunk.extend_from_slice(payload);
            data.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            data.extend_from_slice(&chunk);
            data.extend_from_slice(&crc32fast::hash(&chunk).to_be_bytes());
        }
        let clean = strip_image_metadata("image/png", &data).expect("valid png");
        assert_eq!(&clean[37..41], b"eXIf");
        let length = u32::from_be_bytes(clean[33..37].try_into().unwrap()) as usize;
        assert_eq!(read_orientation(&clean[41..41 + length]), 6);
        assert!(!clean
            .windows(12)
            .any(|w| w == [40, 1, 0, 0, 24, 1, 0, 0, 5, 1, 0, 0]));
        // Idempotente, y de paso comprueba el CRC del chunk nuevo.
        assert_eq!(strip_image_metadata("image/png", &clean).unwrap(), clean);
    }

    #[test]
    fn webp_drops_exif_and_xmp_chunks_and_fixes_riff_size() {
        let mut data = b"RIFF".to_vec();
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(b"WEBP");
        for (kind, payload) in [
            (b"VP8X".as_slice(), vec![12, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            (b"EXIF".as_slice(), b"gps-coords".to_vec()),
            (b"XMP ".as_slice(), b"<x:xmpmeta/>".to_vec()),
            (b"VP8 ".as_slice(), vec![0, 0, 0, 0x9d, 1, 0x2a, 1, 0, 1, 0]),
        ] {
            data.extend_from_slice(kind);
            data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            data.extend_from_slice(&payload);
            if payload.len() % 2 == 1 {
                data.push(0);
            }
        }
        let size = (data.len() - 8) as u32;
        data[4..8].copy_from_slice(&size.to_le_bytes());
        let clean = strip_image_metadata("image/webp", &data).expect("valid webp");
        assert_eq!(clean[20] & 0x0c, 0);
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
        data.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x00\x00\x00");
        data.extend_from_slice(&[0x21, 0xF9, 4, 0, 0, 0, 0, 0]); // control gráfico (se conserva)
        data.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 1, 0, 0]);
        data.push(0x3B);
        let clean = strip_image_metadata("image/gif", &data).expect("valid gif");
        assert!(!clean.windows(3).any(|w| w == b"GPS"));
        assert!(clean.windows(2).any(|w| w == [0x21, 0xF9]));
        assert!(clean.windows(11).any(|w| w == b"NETSCAPE2.0"));
        assert!(clean.ends_with(&[0x3B]));
    }

    #[test]
    fn gif_without_trailer_gets_one_but_a_cut_frame_is_rejected() {
        let mut data = b"GIF89a".to_vec();
        data.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0]);
        // Sin ningún fotograma no hay imagen que salvar.
        assert!(strip_image_metadata("image/gif", &data).is_none());
        data.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 1, 0, 0]);
        let clean = strip_image_metadata("image/gif", &data).expect("valid gif");
        assert_eq!(clean[..data.len()], data[..]);
        assert_eq!(clean[data.len()..], [0x3B]);
        for cut in 1..14 {
            let short = &data[..data.len() - cut];
            assert!(strip_image_metadata("image/gif", short).is_none(), "{cut}");
        }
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
