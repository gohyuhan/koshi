//! Tests for the parts of the clipboard reader that read bytes: the hex of
//! `osascript`, the BMP file a `CF_DIB` bitmap is wrapped in, and the
//! deadline of a reader tool on Unix.

use super::*;

#[test]
fn osascript_png_data_decodes_its_hex_with_or_without_a_line_end() {
    assert_eq!(
        parse_osascript_png_data("«data PNGf89504E47»\n"),
        Some(vec![0x89, 0x50, 0x4e, 0x47])
    );
    assert_eq!(
        parse_osascript_png_data("«data PNGf89504e47»"),
        Some(vec![0x89, 0x50, 0x4e, 0x47])
    );
}

#[test]
fn osascript_output_that_is_no_png_data_gives_nothing() {
    for osascript_output in [
        "«data TIFF4D4D»",
        "«data PNGf895»",
        "«data PNGfZZ»",
        "",
        "89504e47",
    ] {
        assert_eq!(
            parse_osascript_png_data(osascript_output),
            None,
            "{osascript_output:?}"
        );
    }
}

/// A 40-byte `BITMAPINFOHEADER` for a bitmap of `bit_count` bits a pixel with
/// `compression` and `used_color_count`, followed by `trailing_bytes`.
fn build_info_header(
    bit_count: u16,
    compression: u32,
    used_color_count: u32,
    trailing_bytes: &[u8],
) -> Vec<u8> {
    let mut dib_bytes = Vec::new();
    dib_bytes.extend_from_slice(&40u32.to_le_bytes());
    dib_bytes.extend_from_slice(&1i32.to_le_bytes());
    dib_bytes.extend_from_slice(&1i32.to_le_bytes());
    dib_bytes.extend_from_slice(&1u16.to_le_bytes());
    dib_bytes.extend_from_slice(&bit_count.to_le_bytes());
    dib_bytes.extend_from_slice(&compression.to_le_bytes());
    dib_bytes.extend_from_slice(&[0; 12]);
    dib_bytes.extend_from_slice(&used_color_count.to_le_bytes());
    dib_bytes.extend_from_slice(&[0; 4]);
    dib_bytes.extend_from_slice(trailing_bytes);
    dib_bytes
}

#[test]
fn a_bitmap_file_points_past_the_header_the_masks_and_the_color_table() {
    let true_color_dib = build_info_header(32, 0, 0, &[1, 2, 3, 4]);
    let true_color_file = build_bitmap_file_bytes(&true_color_dib).expect("a 40-byte header");
    assert_eq!(&true_color_file[..2], b"BM");
    assert_eq!(true_color_file[2..6], 58u32.to_le_bytes());
    assert_eq!(true_color_file[10..14], 54u32.to_le_bytes());
    assert_eq!(&true_color_file[14..], true_color_dib.as_slice());

    let bitfields_dib = build_info_header(32, 3, 0, &[0; 16]);
    let bitfields_file = build_bitmap_file_bytes(&bitfields_dib).expect("a 40-byte header");
    assert_eq!(bitfields_file[10..14], 66u32.to_le_bytes());

    let palette_dib = build_info_header(8, 0, 0, &[]);
    let palette_file = build_bitmap_file_bytes(&palette_dib).expect("a 40-byte header");
    assert_eq!(palette_file[10..14], (54u32 + 256 * 4).to_le_bytes());

    let used_palette_dib = build_info_header(8, 0, 2, &[]);
    let used_palette_file = build_bitmap_file_bytes(&used_palette_dib).expect("a 40-byte header");
    assert_eq!(used_palette_file[10..14], (54u32 + 2 * 4).to_le_bytes());
}

#[test]
fn a_bitmap_shorter_than_its_header_gives_no_file() {
    assert_eq!(build_bitmap_file_bytes(&[40, 0, 0]), None);
    assert_eq!(build_bitmap_file_bytes(&12u32.to_le_bytes()), None);
}

#[cfg(unix)]
#[test]
fn a_reader_tool_that_prints_and_exits_gives_its_output() {
    let deadline = Instant::now() + std::time::Duration::from_secs(5);

    assert_eq!(
        platform::run_tool_by_deadline(
            std::path::Path::new("/bin/sh"),
            "sh",
            &["-c", "printf abc"],
            deadline
        ),
        Ok(b"abc".to_vec())
    );
    assert_eq!(
        platform::run_tool_by_deadline(
            std::path::Path::new("/bin/sh"),
            "sh",
            &["-c", "printf abc; exit 3"],
            deadline
        ),
        Err(ClipboardReadError::ReadFailed {
            error_detail: "sh ended with exit status: 3".to_string()
        })
    );
}

#[cfg(unix)]
#[test]
fn a_reader_tool_that_closes_its_output_and_does_not_exit_is_killed_at_the_deadline() {
    let started_at = Instant::now();

    let read_result = platform::run_tool_by_deadline(
        std::path::Path::new("/bin/sh"),
        "sh",
        &["-c", "printf abc; exec >&-; sleep 30"],
        started_at + std::time::Duration::from_millis(300),
    );

    assert_eq!(read_result, Err(ClipboardReadError::TimedOut));
    assert!(started_at.elapsed() < std::time::Duration::from_secs(10));
}
