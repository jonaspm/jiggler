//! Pure RGBA icon artwork shared by the runtime tray icon and the build-time
//! executable icon. Keep this module free of Win32 imports: `build.rs`
//! includes the source file directly to render the `.ico` resource.

/// Build a square RGBA icon without external image resources.
///
/// Green with a white dot means ON; gray with a white bar means OFF. A soft
/// circular edge keeps the small icon legible without an embedded asset. The
/// geometry is defined in 32x32 units and scaled to the requested pixel size.
pub(crate) fn icon_pixels(size: u32, enabled: bool) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    let background = if enabled {
        [38, 170, 92]
    } else {
        [96, 100, 108]
    };
    let border = if enabled { [20, 110, 58] } else { [58, 62, 68] };
    let scale = 32.0 / size as f32;
    let center = size as f32 / 2.0;

    for y in 0..size {
        for x in 0..size {
            let fx = (x as f32 + 0.5 - center) * scale;
            let fy = (y as f32 + 0.5 - center) * scale;
            let distance = (fx * fx + fy * fy).sqrt() / 14.5;
            if distance > 1.0 {
                pixels.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }

            let alpha = ((1.0 - distance) * (40.0 * size as f32 / 32.0)).clamp(0.0, 1.0);
            let on_glyph = enabled && fx * fx + fy * fy <= 14.0;
            let off_glyph = !enabled && fx.abs() <= 1.8 && fy.abs() <= 5.2;
            let color = if on_glyph || off_glyph {
                [255, 255, 255]
            } else if distance > 0.80 {
                border
            } else {
                background
            };
            pixels.extend_from_slice(&[color[0], color[1], color[2], (alpha * 255.0) as u8]);
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every requested icon size renders a complete, non-empty RGBA image.
    #[test]
    fn icon_renders_at_every_size() {
        for size in [16, 24, 32, 48, 64] {
            let off = icon_pixels(size, false);
            let on = icon_pixels(size, true);
            assert_eq!(off.len(), (size * size * 4) as usize);
            assert_eq!(on.len(), off.len());
            assert_ne!(off, on);
            assert!(off.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0));
            assert!(on.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0));
        }
    }
}
