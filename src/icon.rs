use image::{
    imageops::{self, FilterType},
    RgbaImage,
};

const PNG: &[u8] = include_bytes!("../assets/izanagi_logo.png");

// Só propaga por pixels transparentes ou quase brancos conectados à borda.
// O contorno escuro protege as áreas brancas do tsuru e das ondas.
fn clear_exterior(img: &mut RgbaImage) {
    let (w, h) = img.dimensions();
    let mut queue = std::collections::VecDeque::new();
    let mut seen = vec![false; (w * h) as usize];
    let mut visit = |x: u32, y: u32, queue: &mut std::collections::VecDeque<(u32, u32)>| {
        let i = (y * w + x) as usize;
        if seen[i] {
            return;
        }
        seen[i] = true;
        let p = img.get_pixel_mut(x, y);
        if p[3] == 0 || p.0[..3].iter().all(|&v| v >= 242) {
            p.0 = [0; 4];
            queue.push_back((x, y));
        }
    };
    for x in 0..w {
        visit(x, 0, &mut queue);
        visit(x, h - 1, &mut queue);
    }
    for y in 0..h {
        visit(0, y, &mut queue);
        visit(w - 1, y, &mut queue);
    }
    while let Some((x, y)) = queue.pop_front() {
        if x > 0 {
            visit(x - 1, y, &mut queue)
        }
        if y > 0 {
            visit(x, y - 1, &mut queue)
        }
        if x + 1 < w {
            visit(x + 1, y, &mut queue)
        }
        if y + 1 < h {
            visit(x, y + 1, &mut queue)
        }
    }
}

pub(crate) fn rgba(size: u32) -> Result<Vec<u8>, String> {
    let mut img = image::load_from_memory_with_format(PNG, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?
        .into_rgba8();
    clear_exterior(&mut img);
    // Filtrar em alfa pré-multiplicado evita halo branco ao reduzir para a barra escura.
    for px in img.as_mut().chunks_exact_mut(4) {
        let a = px[3] as u16;
        if a != 255 {
            for c in &mut px[..3] {
                *c = ((*c as u16 * a + 127) / 255) as u8;
            }
        }
    }
    let small = imageops::thumbnail(&img, 128, 128);
    let mut out = imageops::resize(&small, size, size, FilterType::Lanczos3).into_raw();
    for px in out.chunks_exact_mut(4) {
        let a = px[3] as u16;
        if a > 0 {
            for c in &mut px[..3] {
                *c = ((*c as u16 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flood_fill_preserves_enclosed_white() {
        let mut img = RgbaImage::from_pixel(7, 7, image::Rgba([255; 4]));
        for i in 1..6 {
            for (x, y) in [(i, 1), (i, 5), (1, i), (5, i)] {
                img.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
            }
        }
        clear_exterior(&mut img);
        assert_eq!(img[(0, 0)][3], 0);
        assert_eq!(img[(3, 3)].0, [255; 4]);
        assert_eq!(img[(1, 1)].0, [0, 0, 0, 255]);
    }
    #[test]
    fn logo_has_transparent_corners_and_opaque_detail() {
        let pixels = rgba(64).unwrap();
        assert_eq!(pixels.len(), 64 * 64 * 4);
        for i in [0, 63, 4032, 4095] {
            assert_eq!(pixels[i * 4 + 3], 0);
        }
        assert!(pixels.chunks_exact(4).any(|p| p.iter().all(|&v| v > 235)));
        assert!(pixels
            .chunks_exact(4)
            .any(|p| p[2] > 180 && p[0] < 100 && p[3] > 230));
    }
}
