//! Recognizes red unread badges in tray icon bitmaps.

use rf_win::trayhost::IconBitmap;

/// Recognizes a new badge added over the same artwork. Seeing a red icon on its own says nothing about unread messages.
pub(super) fn has_new_red_badge(previous: &IconBitmap, next: &IconBitmap) -> bool {
    let (Some(before), Some(after)) = (icon_pixels(previous), icon_pixels(next)) else { return false };
    if (previous.width, previous.height) != (next.width, next.height) {
        return false;
    }
    let (width, height) = (next.width as usize, next.height as usize);
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
    let (mut visible, mut kept) = (0, 0);
    for (i, (&old, &new)) in before.iter().zip(after).enumerate() {
        let same = pixels_match(old, new);
        if old[3] >= 128 {
            visible += 1;
            kept += usize::from(same);
        }
        if !same {
            let (x, y) = (i % width, i / width);
            left = left.min(x);
            top = top.min(y);
            right = right.max(x);
            bottom = bottom.max(y);
        }
    }
    // Count preserved opaque artwork instead of transparent padding around an icon that was replaced.
    if left == width || visible == 0 || kept * 4 < visible * 3 {
        return false;
    }
    let (changed_width, changed_height) = (right - left + 1, bottom - top + 1);
    if changed_width * 4 > width * 3 || changed_height * 4 > height * 3 || changed_width * changed_height > before.len() / 3 {
        return false;
    }

    // A change to white digits on existing red artwork does not establish that a new badge appeared.
    let pad = (width.min(height) / 16).max(1);
    let old_red = (top.saturating_sub(pad)..=(bottom + pad).min(height - 1))
        .flat_map(|y| (left.saturating_sub(pad)..=(right + pad).min(width - 1)).map(move |x| before[y * width + x]))
        .filter(|&pixel| is_badge_red(pixel))
        .count();
    if old_red >= minimum_support(before.len()) {
        return false;
    }

    let new_red = before.iter().zip(after).map(|(&old, &new)| !pixels_match(old, new) && !is_badge_red(old) && is_badge_red(new)).collect();
    has_connected_red(new_red, width, height)
}

fn icon_pixels(icon: &IconBitmap) -> Option<&[[u8; 4]]> {
    let (width, height) = (icon.width as usize, icon.height as usize);
    let (pixels, remainder) = icon.bgra.as_chunks::<4>();
    (width >= 2 && height >= 2 && width.checked_mul(height) == Some(pixels.len()) && remainder.is_empty()).then_some(pixels)
}

fn pixels_match(old: [u8; 4], new: [u8; 4]) -> bool {
    (old[3] < 32 && new[3] < 32) || old.into_iter().zip(new).all(|(a, b)| a.abs_diff(b) <= 12)
}

fn minimum_support(pixel_count: usize) -> usize {
    // A tiny tray icon may have only a few solid pixels around the antialiased edge or white digits.
    pixel_count.div_ceil(180).max(3)
}

fn has_connected_red(mut red: Vec<bool>, width: usize, height: usize) -> bool {
    let minimum = minimum_support(red.len());
    if red.iter().filter(|&&pixel| pixel).take(minimum).count() < minimum {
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
        assert!(has_new_red_badge(&icon(16, GREEN), &small));

        let mut large = icon(64, GREEN);
        for y in 36..44 {
            for x in 5..13 {
                let pixel = if x == 8 && (38..=42).contains(&y) { [255; 4] } else { RED };
                put(&mut large, x, y, pixel);
            }
        }
        assert!(has_new_red_badge(&icon(64, GREEN), &large));
    }

    #[test]
    fn ignores_green_icons_transparent_red_and_scattered_pixels() {
        let mut image = icon(16, GREEN);
        assert!(!has_new_red_badge(&image, &image));
        for (x, y) in [(12, 1), (13, 1), (13, 2)] {
            put(&mut image, x, y, [75, 68, 235, 20]);
        }
        for (x, y) in [(2, 2), (5, 5), (8, 8)] {
            put(&mut image, x, y, RED);
        }
        assert!(!has_new_red_badge(&icon(16, GREEN), &image));
        assert!(!has_new_red_badge(&icon(16, GREEN), &icon(16, RED)));
    }

    #[test]
    fn recognizes_a_local_badge_even_if_the_icon_contains_other_red_artwork() {
        let mut base = icon(16, GREEN);
        for (x, y) in [(1, 7), (2, 7), (2, 8)] {
            put(&mut base, x, y, RED);
        }
        let mut unread = base.clone();
        for (x, y) in [(12, 1), (13, 1), (13, 2)] {
            put(&mut unread, x, y, RED);
        }
        assert!(has_new_red_badge(&base, &unread));
        assert!(!has_new_red_badge(&unread, &unread));
        assert!(!has_new_red_badge(&unread, &base));
    }

    #[test]
    fn ignores_icon_replacement_inside_transparent_padding_and_size_changes() {
        let mut base = icon(16, [0; 4]);
        let mut replacement = base.clone();
        for y in 6..10 {
            for x in 6..10 {
                put(&mut base, x, y, GREEN);
                put(&mut replacement, x, y, RED);
            }
        }
        assert!(!has_new_red_badge(&base, &replacement));
        assert!(!has_new_red_badge(&base, &icon(32, RED)));
    }

    #[test]
    fn ignores_updates_to_an_existing_badge() {
        let mut old = icon(16, GREEN);
        for y in 1..7 {
            for x in 9..15 {
                put(&mut old, x, y, RED);
            }
        }
        let mut new = old.clone();
        for y in 3..6 {
            put(&mut old, 11, y, [255; 4]);
            put(&mut new, 12, y, [255; 4]);
        }
        assert!(!has_new_red_badge(&old, &new));
    }
}
