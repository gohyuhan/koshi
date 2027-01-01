//! Tests of the QR code picture of `koshi invite --qr`.

use super::*;
use crate::invite::tests::{
    build_invite_code_text, build_ip_address, build_longest_invite_code_text, decode_qr_gray_levels,
};

/// Cells of 10 by 20 pixels.
fn build_test_cell_size() -> PixelCellSize {
    PixelCellSize::from_pixel_dimensions(10, 20).expect("a nonzero cell size")
}

/// The text that a QR reader finds in `picture`.
fn decode_qr_picture(picture: &DecodedImage) -> String {
    let gray_levels = picture
        .rgba_bytes
        .chunks_exact(4)
        .map(|rgba_pixel| rgba_pixel[0])
        .collect();
    decode_qr_gray_levels(gray_levels, picture.pixel_width, picture.pixel_height)
}

/// The red, green, blue and alpha bytes of the pixel at `pixel_x`, `pixel_y`.
fn read_pixel(picture: &DecodedImage, pixel_x: u32, pixel_y: u32) -> [u8; 4] {
    let pixel_offset = ((pixel_y * picture.pixel_width + pixel_x) * 4) as usize;
    picture.rgba_bytes[pixel_offset..pixel_offset + 4]
        .try_into()
        .expect("four bytes a pixel")
}

#[test]
fn the_picture_of_a_short_code_and_of_the_longest_code_reads_back_as_the_code() {
    for invite_code_text in [
        build_invite_code_text("desk", vec![build_ip_address("192.0.2.20")]),
        build_longest_invite_code_text(),
    ] {
        let picture =
            render_invite_qr_picture(&invite_code_text, 4000, 4000, build_test_cell_size())
                .expect("the code fits 4000 by 4000 pixels");

        assert_eq!(decode_qr_picture(&picture), invite_code_text);
    }
}

#[test]
fn the_picture_of_a_code_at_4_pixels_a_module_reads_back_as_the_code() {
    let invite_code_text = build_invite_code_text("desk", vec![build_ip_address("192.0.2.20")]);
    let side_module_count = (QrCode::encode_text(&invite_code_text, QrCodeEcc::High)
        .expect("the code fits")
        .size()
        + 8) as u32;

    let picture = render_invite_qr_picture(
        &invite_code_text,
        side_module_count * 5 - 1,
        4000,
        build_test_cell_size(),
    )
    .expect("the code fits at 4 pixels a module");

    assert_eq!(
        picture.pixel_width,
        (side_module_count * 4).next_multiple_of(10)
    );
    assert_eq!(decode_qr_picture(&picture), invite_code_text);
}

#[test]
fn the_picture_covers_whole_cells_within_the_space_at_10_pixels_a_module_at_most() {
    let invite_code_text = build_invite_code_text("desk", vec![build_ip_address("192.0.2.20")]);
    let side_module_count = (QrCode::encode_text(&invite_code_text, QrCodeEcc::High)
        .expect("the code fits")
        .size()
        + 8) as u32;

    let picture = render_invite_qr_picture(&invite_code_text, 4000, 4000, build_test_cell_size())
        .expect("the code fits 4000 by 4000 pixels");

    assert_eq!(
        (picture.pixel_width, picture.pixel_height),
        (
            (side_module_count * 10).next_multiple_of(10),
            (side_module_count * 10).next_multiple_of(20)
        )
    );
    assert_eq!(
        picture.rgba_bytes.len(),
        (picture.pixel_width * picture.pixel_height * 4) as usize
    );
}

#[test]
fn no_picture_is_drawn_in_a_space_below_4_pixels_a_module() {
    let invite_code_text = build_invite_code_text("desk", vec![build_ip_address("192.0.2.20")]);
    let side_module_count = (QrCode::encode_text(&invite_code_text, QrCodeEcc::High)
        .expect("the code fits")
        .size()
        + 8) as u32;

    assert_eq!(
        render_invite_qr_picture(
            &invite_code_text,
            side_module_count * 4 - 1,
            4000,
            build_test_cell_size()
        ),
        None
    );
}

#[test]
fn a_dark_module_is_a_round_dot_and_the_middle_holds_the_logo() {
    let invite_code_text = build_invite_code_text("desk", vec![build_ip_address("192.0.2.20")]);
    let qr_code = QrCode::encode_text(&invite_code_text, QrCodeEcc::High).expect("the code fits");
    let code_module_count = qr_code.size();
    let logo_area = LogoArea::from_code_module_count(code_module_count);
    let (dark_module_column, dark_module_row) = (0..code_module_count)
        .flat_map(|module_row| {
            (0..code_module_count).map(move |module_column| (module_column, module_row))
        })
        .find(|&(module_column, module_row)| {
            qr_code.get_module(module_column, module_row)
                && !is_in_position_mark(module_column, module_row, code_module_count)
                && !logo_area.is_cleared_module(module_column, module_row)
        })
        .expect("a code has a dark data module");

    let picture = render_invite_qr_picture(&invite_code_text, 4000, 4000, build_test_cell_size())
        .expect("the code fits 4000 by 4000 pixels");

    let module_first_x = (dark_module_column + QR_QUIET_ZONE_MODULE_COUNT) as u32 * 10;
    let module_first_y = (dark_module_row + QR_QUIET_ZONE_MODULE_COUNT) as u32 * 10;
    assert_eq!(
        read_pixel(&picture, module_first_x + 5, module_first_y + 5),
        [0, 0, 0, 255]
    );
    assert_eq!(
        read_pixel(&picture, module_first_x, module_first_y),
        [255, 255, 255, 255]
    );
    let logo_pixel_side = logo_area.logo_module_count as u32 * 10;
    let logo_first_pixel = (logo_area.first_logo_module + QR_QUIET_ZONE_MODULE_COUNT) as u32 * 10;
    let logo_square = render_logo_square(logo_pixel_side);
    for (logo_x, logo_y) in [
        (0, 0),
        (logo_pixel_side / 2, logo_pixel_side / 2),
        (logo_pixel_side / 4, logo_pixel_side / 2),
        (logo_pixel_side - 1, logo_pixel_side - 1),
    ] {
        assert_eq!(
            read_pixel(
                &picture,
                logo_first_pixel + logo_x,
                logo_first_pixel + logo_y
            ),
            logo_square.get_pixel(logo_x, logo_y).0
        );
    }
    assert_eq!(logo_square.get_pixel(0, 0).0, [255, 255, 255, 255]);
    assert_eq!(
        logo_square
            .get_pixel(logo_pixel_side / 10, logo_pixel_side / 2)
            .0,
        [0, 0, 0, 255]
    );
}

#[test]
fn a_rounded_square_covers_its_middle_and_leaves_its_corner() {
    assert_eq!(compute_rounded_square_coverage(0.0, 0.0, 10.0, 4.0), 1.0);
    assert_eq!(compute_rounded_square_coverage(9.5, 0.0, 10.0, 4.0), 1.0);
    assert_eq!(compute_rounded_square_coverage(9.5, 9.5, 10.0, 4.0), 0.0);
    assert_eq!(compute_rounded_square_coverage(10.0, 0.0, 10.0, 4.0), 0.5);
}
