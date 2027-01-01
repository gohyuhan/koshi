//! The QR code of `koshi invite --qr` as a picture: round dots, rounded
//! position marks, and the koshi logo in the middle.

use image::imageops::{self, FilterType};
use image::{ImageFormat, RgbaImage};
use koshi_core::geometry::PixelCellSize;
use koshi_image::DecodedImage;
use qrcodegen::{QrCode, QrCodeEcc};

use super::QR_QUIET_ZONE_MODULE_COUNT;

#[cfg(test)]
mod tests;

/// The koshi logo, 256 by 256 pixels: white strokes on black.
const KOSHI_LOGO_PNG_BYTES: &[u8] = include_bytes!("../../../../../assets/koshi-qr-logo.png");

/// The smallest module a picture draws, in pixels.
const MIN_MODULE_PIXEL_COUNT: u32 = 4;

/// The largest module a picture draws, in pixels.
const MAX_MODULE_PIXEL_COUNT: u32 = 10;

/// The radius of the dot of a dark module, in modules.
const DOT_RADIUS_MODULE_COUNT: f32 = 0.45;

/// The side of the logo, as a share of the side of the code without its quiet
/// zone.
const LOGO_SIDE_SHARE: f32 = 0.2;

/// The radius of the corners of the logo, as a share of its side.
const LOGO_CORNER_RADIUS_SHARE: f32 = 0.2;

/// The side of a position mark, in modules.
const POSITION_MARK_MODULE_COUNT: i32 = 7;

/// The radius of the outer corners of the ring of a position mark, in modules.
const POSITION_RING_OUTER_RADIUS_MODULE_COUNT: f32 = 2.0;

/// The radius of the corners of the hole of the ring of a position mark, in
/// modules.
const POSITION_RING_HOLE_RADIUS_MODULE_COUNT: f32 = 1.2;

/// The radius of the round center of a position mark, in modules.
const POSITION_CENTER_RADIUS_MODULE_COUNT: f32 = 1.5;

/// The picture of the QR code of `invite_code_text` that covers whole cells of
/// `cell_size` and fits `maximum_pixel_width` by `maximum_pixel_height`, or
/// `None` when the code does not fit at 4 pixels a module.
///
/// The code holds `invite_code_text` as it is, at error correction level H in
/// the smallest version that holds it. Its modules are as large as fits, from
/// 4 to 10 pixels. The picture is white, with a quiet zone of 4 modules left and
/// above the code, and to the end of the last cell right and below it. A dark
/// module is a black dot. Each of the three position marks is a black ring
/// with rounded corners, 2 modules of radius outside and 1.2 inside, around a
/// black circle 3 modules across. The middle of the code holds the koshi logo
/// with rounded corners, on an odd number of modules near a fifth of the side
/// of the code, with one module of white around it.
///
/// Example: a code of 61 modules on cells of 10 by 20 pixels, in 800 by 500
/// pixels, draws 7 pixels a module: 483 pixels of code and quiet zone, in a
/// picture of 490 by 500 pixels.
///
/// # Panics
/// When `invite_code_text` is longer than a code at level H holds, 1273 bytes.
#[must_use]
pub fn render_invite_qr_picture(
    invite_code_text: &str,
    maximum_pixel_width: u32,
    maximum_pixel_height: u32,
    cell_size: PixelCellSize,
) -> Option<DecodedImage> {
    // A code that `koshi invite` makes is 1129 bytes at most.
    let qr_code = QrCode::encode_text(invite_code_text, QrCodeEcc::High)
        .expect("an invite code fits in a QR code at level H");
    let side_module_count = (qr_code.size() + 2 * QR_QUIET_ZONE_MODULE_COUNT) as u32;
    let cell_pixel_width = u32::from(cell_size.get_pixel_width());
    let cell_pixel_height = u32::from(cell_size.get_pixel_height());
    (MIN_MODULE_PIXEL_COUNT..=MAX_MODULE_PIXEL_COUNT)
        .rev()
        .find_map(|module_pixel_count| {
            let side_pixel_count = side_module_count * module_pixel_count;
            let pixel_width = side_pixel_count.next_multiple_of(cell_pixel_width);
            let pixel_height = side_pixel_count.next_multiple_of(cell_pixel_height);
            if pixel_width > maximum_pixel_width || pixel_height > maximum_pixel_height {
                return None;
            }
            Some(draw_qr_picture(
                &qr_code,
                module_pixel_count,
                pixel_width,
                pixel_height,
            ))
        })
}

/// Draw `qr_code` at `module_pixel_count` pixels a module on a white picture
/// of `pixel_width` by `pixel_height`, as [`render_invite_qr_picture`] states.
fn draw_qr_picture(
    qr_code: &QrCode,
    module_pixel_count: u32,
    pixel_width: u32,
    pixel_height: u32,
) -> DecodedImage {
    let module_size = module_pixel_count as f32;
    let code_module_count = qr_code.size();
    let mut darkness_by_pixel = PixelDarkness::from_picture_size(pixel_width, pixel_height);
    let logo_area = LogoArea::from_code_module_count(code_module_count);
    for module_row in 0..code_module_count {
        for module_column in 0..code_module_count {
            if !qr_code.get_module(module_column, module_row)
                || is_in_position_mark(module_column, module_row, code_module_count)
                || logo_area.is_cleared_module(module_column, module_row)
            {
                continue;
            }
            let center_x = compute_module_center_pixel(module_column, module_size);
            let center_y = compute_module_center_pixel(module_row, module_size);
            let dot_radius = DOT_RADIUS_MODULE_COUNT * module_size;
            darkness_by_pixel.paint_shape(center_x, center_y, dot_radius, |pixel_x, pixel_y| {
                let distance = (pixel_x - center_x).hypot(pixel_y - center_y);
                (dot_radius - distance + 0.5).clamp(0.0, 1.0)
            });
        }
    }
    for (mark_column, mark_row) in [
        (0, 0),
        (code_module_count - POSITION_MARK_MODULE_COUNT, 0),
        (0, code_module_count - POSITION_MARK_MODULE_COUNT),
    ] {
        let half_mark_side = POSITION_MARK_MODULE_COUNT as f32 / 2.0;
        let center_x = (mark_column + QR_QUIET_ZONE_MODULE_COUNT) as f32 * module_size
            + half_mark_side * module_size;
        let center_y = (mark_row + QR_QUIET_ZONE_MODULE_COUNT) as f32 * module_size
            + half_mark_side * module_size;
        darkness_by_pixel.paint_shape(
            center_x,
            center_y,
            half_mark_side * module_size,
            |pixel_x, pixel_y| {
                let outer_coverage = compute_rounded_square_coverage(
                    pixel_x - center_x,
                    pixel_y - center_y,
                    half_mark_side * module_size,
                    POSITION_RING_OUTER_RADIUS_MODULE_COUNT * module_size,
                );
                let hole_coverage = compute_rounded_square_coverage(
                    pixel_x - center_x,
                    pixel_y - center_y,
                    (half_mark_side - 1.0) * module_size,
                    POSITION_RING_HOLE_RADIUS_MODULE_COUNT * module_size,
                );
                let center_distance = (pixel_x - center_x).hypot(pixel_y - center_y);
                let center_coverage =
                    (POSITION_CENTER_RADIUS_MODULE_COUNT * module_size - center_distance + 0.5)
                        .clamp(0.0, 1.0);
                (outer_coverage * (1.0 - hole_coverage)).max(center_coverage)
            },
        );
    }
    let mut rgba_bytes = darkness_by_pixel.render_rgba_bytes();
    let logo_pixel_side = logo_area.logo_module_count as u32 * module_pixel_count;
    let logo_first_pixel =
        (logo_area.first_logo_module + QR_QUIET_ZONE_MODULE_COUNT) as u32 * module_pixel_count;
    let logo_square = render_logo_square(logo_pixel_side);
    for (logo_x, logo_y, logo_pixel) in logo_square.enumerate_pixels() {
        let pixel_offset =
            (((logo_first_pixel + logo_y) * pixel_width + logo_first_pixel + logo_x) * 4) as usize;
        rgba_bytes[pixel_offset..pixel_offset + 4].copy_from_slice(&logo_pixel.0);
    }
    DecodedImage {
        pixel_width,
        pixel_height,
        rgba_bytes,
    }
}

/// The koshi logo, `logo_pixel_side` pixels a side, with rounded corners, over
/// white.
fn render_logo_square(logo_pixel_side: u32) -> RgbaImage {
    let koshi_logo = image::load_from_memory_with_format(KOSHI_LOGO_PNG_BYTES, ImageFormat::Png)
        .expect("the embedded koshi logo is a PNG")
        .to_rgba8();
    let mut logo_square = imageops::resize(
        &koshi_logo,
        logo_pixel_side,
        logo_pixel_side,
        FilterType::Triangle,
    );
    let half_logo_side = logo_pixel_side as f32 / 2.0;
    let corner_radius = LOGO_CORNER_RADIUS_SHARE * logo_pixel_side as f32;
    for (logo_x, logo_y, logo_pixel) in logo_square.enumerate_pixels_mut() {
        let corner_coverage = compute_rounded_square_coverage(
            logo_x as f32 + 0.5 - half_logo_side,
            logo_y as f32 + 0.5 - half_logo_side,
            half_logo_side,
            corner_radius,
        );
        let logo_alpha = corner_coverage * f32::from(logo_pixel.0[3]) / 255.0;
        for channel in &mut logo_pixel.0[..3] {
            *channel =
                (f32::from(*channel) * logo_alpha + 255.0 * (1.0 - logo_alpha)).round() as u8;
        }
        logo_pixel.0[3] = 255;
    }
    logo_square
}

/// The pixel at which the module `module_index` of a code centers, on either
/// axis, at `module_size` pixels a module.
fn compute_module_center_pixel(module_index: i32, module_size: f32) -> f32 {
    (module_index + QR_QUIET_ZONE_MODULE_COUNT) as f32 * module_size + module_size / 2.0
}

/// Whether the module at `module_column`, `module_row` of a code of
/// `code_module_count` modules a side lies in one of its three position marks.
fn is_in_position_mark(module_column: i32, module_row: i32, code_module_count: i32) -> bool {
    let far_mark_start = code_module_count - POSITION_MARK_MODULE_COUNT;
    let is_near_column = module_column < POSITION_MARK_MODULE_COUNT;
    let is_near_row = module_row < POSITION_MARK_MODULE_COUNT;
    let is_in_top_left_mark = is_near_column && is_near_row;
    let is_in_top_right_mark = module_column >= far_mark_start && is_near_row;
    let is_in_bottom_left_mark = is_near_column && module_row >= far_mark_start;
    is_in_top_left_mark || is_in_top_right_mark || is_in_bottom_left_mark
}

/// How much of the pixel at `offset_x`, `offset_y` from the center of a
/// square with rounded corners the square covers, from `0.0` to `1.0`. The
/// square is `2 * half_side` pixels a side, and its corners have a radius of
/// `corner_radius` pixels. The edge blends over one pixel.
fn compute_rounded_square_coverage(
    offset_x: f32,
    offset_y: f32,
    half_side: f32,
    corner_radius: f32,
) -> f32 {
    let inner_x = offset_x.abs() - (half_side - corner_radius);
    let inner_y = offset_y.abs() - (half_side - corner_radius);
    let outside_distance = inner_x.max(0.0).hypot(inner_y.max(0.0));
    let inside_distance = inner_x.max(inner_y).min(0.0);
    let edge_distance = outside_distance + inside_distance - corner_radius;
    (0.5 - edge_distance).clamp(0.0, 1.0)
}

/// The modules in the middle of a code that the logo takes: the logo, and one
/// module of white around it.
struct LogoArea {
    /// The side of the logo, in modules. Odd.
    logo_module_count: i32,
    /// The first module of the logo, on either axis.
    first_logo_module: i32,
}

impl LogoArea {
    /// The logo area of a code of `code_module_count` modules a side.
    fn from_code_module_count(code_module_count: i32) -> Self {
        let rounded_module_count = (code_module_count as f32 * LOGO_SIDE_SHARE).round() as i32;
        let logo_module_count = if rounded_module_count % 2 == 0 {
            rounded_module_count + 1
        } else {
            rounded_module_count
        };
        LogoArea {
            logo_module_count,
            first_logo_module: (code_module_count - logo_module_count) / 2,
        }
    }

    /// Whether the module at `module_column`, `module_row` is under the logo
    /// or in the white around it.
    fn is_cleared_module(&self, module_column: i32, module_row: i32) -> bool {
        let first_cleared_module = self.first_logo_module - 1;
        let last_cleared_module = self.first_logo_module + self.logo_module_count;
        (first_cleared_module..=last_cleared_module).contains(&module_column)
            && (first_cleared_module..=last_cleared_module).contains(&module_row)
    }
}

/// How dark each pixel of a picture is, from `0.0`, white, to `1.0`, black.
struct PixelDarkness {
    /// The width of the picture in pixels.
    pixel_width: u32,
    /// The height of the picture in pixels.
    pixel_height: u32,
    /// The darkness of each pixel, row by row.
    darkness_by_pixel: Vec<f32>,
}

impl PixelDarkness {
    /// A white picture of `pixel_width` by `pixel_height`.
    fn from_picture_size(pixel_width: u32, pixel_height: u32) -> Self {
        PixelDarkness {
            pixel_width,
            pixel_height,
            darkness_by_pixel: vec![0.0; (pixel_width * pixel_height) as usize],
        }
    }

    /// Darken each pixel within `radius` and one pixel more of `center_x`,
    /// `center_y` to what `compute_coverage` gives for the center of that
    /// pixel, where that is darker.
    fn paint_shape(
        &mut self,
        center_x: f32,
        center_y: f32,
        radius: f32,
        compute_coverage: impl Fn(f32, f32) -> f32,
    ) {
        let first_x = (center_x - radius - 1.0).floor().max(0.0) as u32;
        let first_y = (center_y - radius - 1.0).floor().max(0.0) as u32;
        let end_x = ((center_x + radius + 1.0).ceil() as u32).min(self.pixel_width);
        let end_y = ((center_y + radius + 1.0).ceil() as u32).min(self.pixel_height);
        for pixel_y in first_y..end_y {
            for pixel_x in first_x..end_x {
                let coverage = compute_coverage(pixel_x as f32 + 0.5, pixel_y as f32 + 0.5);
                let darkness =
                    &mut self.darkness_by_pixel[(pixel_y * self.pixel_width + pixel_x) as usize];
                *darkness = darkness.max(coverage);
            }
        }
    }

    /// The picture as opaque gray RGBA bytes, row by row.
    fn render_rgba_bytes(&self) -> Vec<u8> {
        self.darkness_by_pixel
            .iter()
            .flat_map(|darkness| {
                let gray_level = (255.0 * (1.0 - darkness)).round() as u8;
                [gray_level, gray_level, gray_level, 255]
            })
            .collect()
    }
}
