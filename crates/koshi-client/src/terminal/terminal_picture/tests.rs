//! Tests of one picture drawn below the cursor.

use super::*;

/// Terminal pictures of `graphics_support` on cells of 10 by 20 pixels.
fn build_terminal_pictures(graphics_support: GraphicsSupport) -> TerminalPictures {
    TerminalPictures {
        graphics_support,
        cell_size: PixelCellSize::from_pixel_dimensions(10, 20).expect("a nonzero cell size"),
    }
}

/// A white picture of `pixel_width` by `pixel_height`.
fn build_white_picture(pixel_width: u32, pixel_height: u32) -> DecodedImage {
    DecodedImage {
        pixel_width,
        pixel_height,
        rgba_bytes: vec![255; (pixel_width * pixel_height * 4) as usize],
    }
}

/// The Sixel support of a terminal with 256 colors and the size limit
/// `maximum_pixel_width` by `maximum_pixel_height`.
fn build_sixel_support(
    maximum_pixel_width: Option<u32>,
    maximum_pixel_height: Option<u32>,
) -> GraphicsSupport {
    GraphicsSupport::Sixel {
        palette_color_count: 256,
        maximum_pixel_width,
        maximum_pixel_height,
    }
}

#[test]
fn the_largest_picture_fills_the_cells_within_the_sixel_size_limit() {
    assert_eq!(
        build_terminal_pictures(GraphicsSupport::Kitty).compute_maximum_picture_size(80, 24),
        (800, 480)
    );
    assert_eq!(
        build_terminal_pictures(build_sixel_support(Some(600), Some(400)))
            .compute_maximum_picture_size(80, 24),
        (600, 400)
    );
    assert_eq!(
        build_terminal_pictures(build_sixel_support(None, None))
            .compute_maximum_picture_size(80, 24),
        (800, 480)
    );
}

#[test]
fn a_kitty_picture_reserves_its_rows_and_places_itself_without_moving_the_cursor() {
    let picture_bytes = build_terminal_pictures(GraphicsSupport::Kitty)
        .encode_picture(build_white_picture(25, 30))
        .expect("the picture encodes");
    let picture_text = String::from_utf8(picture_bytes).expect("Kitty bytes are text");

    let image_id = std::process::id().max(1);
    let transmit_start =
        format!("\r\n\r\n\x1b[2A\x1b7\x1b_Ga=t,f=32,s=25,v=30,i={image_id},q=2,o=z,m=0;");
    assert!(
        picture_text.starts_with(&transmit_start),
        "{picture_text:?}"
    );
    assert!(
        picture_text.ends_with(&format!(
            "\x1b_Ga=p,i={image_id},p=1,x=0,y=0,w=25,h=30,c=3,r=2,C=1,z=0,q=2;\x1b\\\x1b8\x1b[2B"
        )),
        "{picture_text:?}"
    );
}

#[test]
fn an_iterm_picture_names_the_cells_it_covers_between_the_cursor_save_and_restore() {
    let picture_bytes = build_terminal_pictures(GraphicsSupport::Iterm)
        .encode_picture(build_white_picture(20, 40))
        .expect("the picture encodes");

    assert!(picture_bytes.starts_with(
        b"\r\n\r\n\x1b[2A\x1b7\x1b]1337;File=inline=1;width=2;height=2;preserveAspectRatio=0;size="
    ));
    assert!(picture_bytes.ends_with(b"\x1b\\\x1b8\x1b[2B"));
}

#[test]
fn a_sixel_picture_is_one_sixel_string_at_the_cursor_between_the_saved_and_restored_sixel_modes() {
    let picture_bytes = build_terminal_pictures(build_sixel_support(None, None))
        .encode_picture(build_white_picture(20, 40))
        .expect("the picture encodes");

    assert!(picture_bytes.starts_with(
        b"\r\n\r\n\x1b[2A\x1b7\x1b[?80s\x1b[?8452s\x1b[?1070s\x1b[?80l\x1b[?8452l\x1b[?1070h\x1bP"
    ));
    assert!(picture_bytes.ends_with(b"\x1b\\\x1b[?80r\x1b[?8452r\x1b[?1070r\x1b8\x1b[2B"));
}

#[test]
fn a_terminal_that_shows_no_picture_encodes_none() {
    let encode_error = build_terminal_pictures(GraphicsSupport::Unsupported)
        .encode_picture(build_white_picture(20, 40))
        .expect_err("no protocol draws it");

    assert_eq!(encode_error.to_string(), "the terminal shows no picture");
}
