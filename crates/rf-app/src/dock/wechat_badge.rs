//! Detects the red unread badge on a bitmap whose owner is already known to be WeChat.

use rf_win::trayhost::IconBitmap;

pub(super) fn has_red_badge(icon: &IconBitmap) -> bool {
    let (width, height) = (icon.width as usize, icon.height as usize);
    let (pixels, remainder) = icon.bgra.as_chunks::<4>();
    if width < 2 || height < 2 || width.checked_mul(height) != Some(pixels.len()) || !remainder.is_empty() {
        return false;
    }

    // A tiny tray icon may have only a few solid pixels around the antialiased edge or white digits.
    let minimum = pixels.len().div_ceil(180).max(3);
    let mut red: Vec<bool> = pixels.iter().copied().map(is_badge_red).collect();
    let red_count = red.iter().filter(|&&pixel| pixel).count();
    if red_count < minimum || red_count > pixels.len() / 2 {
        return false;
    }

    // Diagonal neighbors count so the white digits can split the red area without hiding the badge.
    let mut pending = Vec::new();
    for start in 0..red.len() {
        if !std::mem::take(&mut red[start]) {
            continue;
        }
        pending.push((start % width, start / width));
        let mut connected = 0;
        while let Some((x, y)) = pending.pop() {
            connected += 1;
            if connected >= minimum {
                return true;
            }
            for row in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                for col in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                    if std::mem::take(&mut red[row * width + col]) {
                        pending.push((col, row));
                    }
                }
            }
        }
    }
    false
}

fn is_badge_red([blue, green, red, alpha]: [u8; 4]) -> bool {
    let [blue, green, red] = [blue, green, red].map(u16::from);
    // Channel ratios keep the hue test independent of alpha premultiplication.
    alpha >= 128 && red >= 120 && green * 100 <= red * 62 && blue * 100 <= red * 72 && blue <= green + 64
}

#[cfg(test)]
mod tests {
    use super::*;

    const GREEN: [u8; 4] = [83, 189, 51, 255];
    const RED: [u8; 4] = [75, 68, 235, 255];

    fn icon(size: u32, fill: [u8; 4]) -> IconBitmap {
        IconBitmap::new(size, size, fill.repeat((size * size) as usize)).unwrap()
    }

    fn put(icon: &mut IconBitmap, x: usize, y: usize, pixel: [u8; 4]) {
        let offset = (y * icon.width as usize + x) * 4;
        icon.bgra[offset..offset + 4].copy_from_slice(&pixel);
    }

    #[test]
    fn recognizes_a_small_dot_and_a_scaled_badge_with_white_digits() {
        let mut small = icon(16, GREEN);
        for (x, y) in [(12, 1), (13, 1), (13, 2)] {
            put(&mut small, x, y, [46, 42, 143, 155]);
        }
        assert!(has_red_badge(&small));

        let mut large = icon(64, GREEN);
        for y in 36..44 {
            for x in 5..13 {
                let pixel = if x == 8 && (38..=42).contains(&y) { [255; 4] } else { RED };
                put(&mut large, x, y, pixel);
            }
        }
        assert!(has_red_badge(&large));
    }

    #[test]
    fn ignores_green_icons_transparent_red_and_scattered_pixels() {
        let mut image = icon(16, GREEN);
        assert!(!has_red_badge(&image));
        for (x, y) in [(12, 1), (13, 1), (13, 2)] {
            put(&mut image, x, y, [75, 68, 235, 20]);
        }
        for (x, y) in [(2, 2), (5, 5), (8, 8)] {
            put(&mut image, x, y, RED);
        }
        assert!(!has_red_badge(&image));
        assert!(!has_red_badge(&icon(16, RED)));
    }
}
