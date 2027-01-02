//! One picture drawn below the cursor on the terminal of this process, such as
//! the QR code of `koshi invite --qr`.

use std::io::{self, Write};
use std::sync::Arc;

use koshi_core::geometry::PixelCellSize;
use koshi_image::DecodedImage;
use koshi_iterm::{ItermEncoder, ItermOutputOptions};
use koshi_kitty::{
    compress_kitty_image, write_kitty_placement, write_kitty_transmit, KittyPlacement,
};
use koshi_sixel::{
    SixelEncodeOptions, SixelEncoder, MAX_PALETTE_COLOR_COUNT, MAX_SIXEL_CHUNK_BYTE_COUNT,
    MIN_PALETTE_COLOR_COUNT,
};

use super::image_output::{
    get_sixel_mode_reset_bytes, get_sixel_mode_restore_bytes, get_sixel_mode_save_bytes,
};
use super::{
    convert_kitty_output_error, probe_terminal, read_local_cell_size, run_with_raw_mode,
    GraphicsSupport, InputReadClock, InputReader, TerminalDevice,
};

#[cfg(test)]
mod tests;

/// How the terminal of this process shows a picture: the protocol its probe
/// proved, and the size of one cell in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalPictures {
    /// The protocol the probe proved. Never [`GraphicsSupport::Unsupported`].
    graphics_support: GraphicsSupport,
    /// The size of one cell in pixels.
    cell_size: PixelCellSize,
}

/// Ask the terminal that standard error writes to how it shows a picture:
/// Kitty, iTerm2 or Sixel, in that order, and the size of one cell in pixels.
/// The queries and the replies go through the terminal device in raw mode, and
/// the wait ends at the reply to the primary device attributes query, or after
/// 300 ms.
///
/// `None` when the terminal device does not open, when the terminal proves no
/// protocol, and when neither the terminal nor the window gives a cell size.
/// Also `None`, with no query written, while the `TMUX` variable is set, as
/// it is in a tmux pane. On Unix, also `None`, with no query written, when
/// standard error, the terminal input or the terminal output is not the
/// controlling terminal of this process (`tcgetsid` fails on it). On Windows, standard error,
/// `CONIN$` and `CONOUT$` belong to the one console of the process.
#[must_use]
pub fn probe_terminal_pictures() -> Option<TerminalPictures> {
    if std::env::var_os("TMUX").is_some() {
        return None;
    }
    #[cfg(unix)]
    rustix::termios::tcgetsid(rustix::stdio::stderr()).ok()?;
    let (mut terminal, event_source) = TerminalDevice::open_terminal_device().ok()?;
    #[cfg(unix)]
    if !terminal.is_controlling_terminal() {
        return None;
    }
    let mut reader =
        InputReader::from_event_source(event_source, Arc::new(InputReadClock::default()));
    let terminal_probe = run_with_raw_mode(
        &mut terminal,
        |terminal| terminal.enter_raw_mode(),
        |terminal| probe_terminal(terminal, &mut reader),
        |terminal| terminal.enter_cooked_mode(),
    )
    .ok()?;
    if terminal_probe.graphics_support == GraphicsSupport::Unsupported {
        return None;
    }
    let cell_size = terminal_probe.cell_size.or_else(read_local_cell_size)?;
    Some(TerminalPictures {
        graphics_support: terminal_probe.graphics_support,
        cell_size,
    })
}

impl TerminalPictures {
    /// The size of one cell in pixels.
    #[must_use]
    pub fn get_cell_size(&self) -> PixelCellSize {
        self.cell_size
    }

    /// The width and the height in pixels of the largest picture that
    /// `column_count` by `row_count` cells hold, within the Sixel size limit
    /// the terminal reported. Example: cells of 10 by 20 pixels and 80 by 24
    /// cells give `(800, 480)`, and a Sixel limit of 600 by 400 gives
    /// `(600, 400)`.
    #[must_use]
    pub fn compute_maximum_picture_size(&self, column_count: u16, row_count: u16) -> (u32, u32) {
        let cells_pixel_width =
            u32::from(column_count) * u32::from(self.cell_size.get_pixel_width());
        let cells_pixel_height =
            u32::from(row_count) * u32::from(self.cell_size.get_pixel_height());
        match self.graphics_support {
            GraphicsSupport::Sixel {
                maximum_pixel_width,
                maximum_pixel_height,
                ..
            } => (
                cells_pixel_width.min(maximum_pixel_width.unwrap_or(u32::MAX)),
                cells_pixel_height.min(maximum_pixel_height.unwrap_or(u32::MAX)),
            ),
            GraphicsSupport::Kitty | GraphicsSupport::Iterm | GraphicsSupport::Unsupported => {
                (cells_pixel_width, cells_pixel_height)
            }
        }
    }

    /// The bytes that draw `picture` from column 0 of the line below the
    /// cursor, and leave the cursor at column 0 of the line below the picture.
    /// The picture covers the whole cells its pixels reach: a picture of 95 by
    /// 40 pixels on cells of 10 by 20 pixels covers 10 columns and 2 rows, and
    /// Kitty and iTerm2 scale it to those cells.
    ///
    /// The bytes are: one `CR LF` per row the picture covers, `CSI <rows> A`,
    /// `ESC 7`, the picture, `ESC 8`, and `CSI <rows> B`. A Kitty picture is
    /// transmitted compressed with this process's id as its image id, then
    /// placed at the cursor with the cursor kept where it is. A Sixel picture
    /// sits between `CSI ? 80 s CSI ? 8452 s CSI ? 1070 s`, which saves the
    /// Sixel modes, `CSI ? 80 l CSI ? 8452 l CSI ? 1070 h`, which draws it at
    /// the cursor, and `CSI ? 80 r CSI ? 8452 r CSI ? 1070 r`, which restores
    /// the modes.
    ///
    /// # Errors
    /// The failure of an encoder for a picture it does not take.
    pub fn encode_picture(&self, picture: DecodedImage) -> io::Result<Vec<u8>> {
        let mut picture_bytes = Vec::new();
        let writer = &mut picture_bytes;
        let column_count = picture
            .pixel_width
            .div_ceil(u32::from(self.cell_size.get_pixel_width()));
        let row_count = picture
            .pixel_height
            .div_ceil(u32::from(self.cell_size.get_pixel_height()));
        for _ in 0..row_count {
            writer.write_all(b"\r\n")?;
        }
        write!(writer, "\x1b[{row_count}A\x1b7")?;
        match self.graphics_support {
            GraphicsSupport::Kitty => {
                let kitty_image_id = std::process::id().max(1);
                let compressed_bytes = compress_kitty_image(&picture, || false)
                    .map_err(convert_kitty_output_error)?
                    .ok_or_else(|| io::Error::other("the Kitty compression was cancelled"))?;
                write_kitty_transmit(
                    writer,
                    picture.pixel_width,
                    picture.pixel_height,
                    kitty_image_id,
                    &compressed_bytes,
                )
                .map_err(convert_kitty_output_error)?;
                write_kitty_placement(
                    writer,
                    &picture,
                    &KittyPlacement {
                        image_id: kitty_image_id,
                        placement_id: 1,
                        source_x_pixels: 0,
                        source_y_pixels: 0,
                        source_width_pixels: picture.pixel_width,
                        source_height_pixels: picture.pixel_height,
                        column_count,
                        row_count,
                        cell_pixel_offset_x: None,
                        cell_pixel_offset_y: None,
                        z_index: 0,
                    },
                )
                .map_err(convert_kitty_output_error)?;
            }
            GraphicsSupport::Iterm => {
                let output_options =
                    ItermOutputOptions::from_cell_dimensions(column_count, row_count)
                        .map_err(io::Error::other)?;
                let mut encoder =
                    ItermEncoder::from_image(&picture, output_options).map_err(io::Error::other)?;
                while let Some(packet_bytes) = encoder.take_next_packet() {
                    writer.write_all(packet_bytes)?;
                }
            }
            GraphicsSupport::Sixel {
                palette_color_count,
                ..
            } => {
                let encode_options = SixelEncodeOptions::with_maximum_palette_color_count(
                    palette_color_count.clamp(MIN_PALETTE_COLOR_COUNT, MAX_PALETTE_COLOR_COUNT),
                );
                let mut encoder =
                    SixelEncoder::with_options(Arc::new(picture), [255, 255, 255], encode_options)
                        .map_err(io::Error::other)?;
                writer.write_all(get_sixel_mode_save_bytes())?;
                writer.write_all(get_sixel_mode_reset_bytes())?;
                while let Some(chunk_bytes) = encoder
                    .take_next_chunk(MAX_SIXEL_CHUNK_BYTE_COUNT)
                    .map_err(io::Error::other)?
                {
                    writer.write_all(chunk_bytes)?;
                }
                writer.write_all(get_sixel_mode_restore_bytes())?;
            }
            GraphicsSupport::Unsupported => {
                return Err(io::Error::other("the terminal shows no picture"));
            }
        }
        write!(writer, "\x1b8\x1b[{row_count}B")?;
        Ok(picture_bytes)
    }
}
