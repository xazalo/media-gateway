use media_gateway::media_sanitize::strip_image_metadata;

#[test]
fn real_images_survive_structural_sanitization() {
    let images: [(&str, &[u8]); 5] = [
        ("image/jpeg", include_bytes!("fixtures/progressive.jpg")),
        ("image/png", include_bytes!("fixtures/image.png")),
        ("image/webp", include_bytes!("fixtures/oriented.webp")),
        ("image/gif", include_bytes!("fixtures/animated.gif")),
        ("image/webp", include_bytes!("fixtures/animated.webp")),
    ];
    for (mime, data) in images {
        let clean = strip_image_metadata(mime, data).expect(mime);
        assert!(!clean
            .windows(b"secret fixture metadata".len())
            .any(|w| w == b"secret fixture metadata"));
        assert_eq!(strip_image_metadata(mime, &clean).unwrap(), clean);
        if mime == "image/gif" {
            assert!(clean.windows(11).any(|w| w == b"NETSCAPE2.0"));
        }
        // A GIF only loses its trailer, which is restored; the rest are cut.
        let cut = strip_image_metadata(mime, &data[..data.len() - 1]);
        if mime == "image/gif" {
            assert_eq!(cut.unwrap(), clean);
            assert!(strip_image_metadata(mime, &data[..data.len() - 2]).is_none());
        } else {
            assert!(cut.is_none());
        }
    }
}

#[test]
fn jpeg_trailing_data_is_removed() {
    let mut image = include_bytes!("fixtures/progressive.jpg").to_vec();
    image.extend_from_slice(b"private trailing data");
    let clean = strip_image_metadata("image/jpeg", &image).unwrap();
    assert!(clean.ends_with(&[0xff, 0xd9]));
    assert!(!clean.windows(21).any(|w| w == b"private trailing data"));
}

#[test]
fn png_bad_crc_is_rejected() {
    let mut image = include_bytes!("fixtures/image.png").to_vec();
    image[29] ^= 1;
    assert!(strip_image_metadata("image/png", &image).is_none());
}
