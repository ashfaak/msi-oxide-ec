use std::path::Path;

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    let t = t.clamp(0.0, 1.0);
    (a as f32 + (b as f32 - a as f32) * t).round() as u8
}

fn lerp_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    [
        lerp_u8(a[0], b[0], t),
        lerp_u8(a[1], b[1], t),
        lerp_u8(a[2], b[2], t),
    ]
}

/// Renders one Oxide EC icon bitmap (top-down RGBA) at `size` x `size`.
fn render_icon_rgba(size: u32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    let center = (size as f32 - 1.0) / 2.0;
    let scale = size as f32 / 64.0;
    let corner_r = 12.0 * scale;
    let half = 30.0 * scale;
    let core_r = 5.5 * scale;
    let arc_inner = 13.0 * scale;
    let arc_outer = 20.0 * scale;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;

            let qx = dx.abs() - (half - corner_r);
            let qy = dy.abs() - (half - corner_r);
            let sd =
                (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - corner_r;

            if sd > 1.0 * scale.max(0.75) {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let aa_band = 1.0 * scale.max(0.75);
            let alpha = if sd > 0.0 {
                ((1.0 - sd / aa_band) * 255.0).clamp(0.0, 255.0) as u8
            } else {
                255
            };

            let dist = (dx * dx + dy * dy).sqrt();
            let angle_deg = dy.atan2(dx).to_degrees();
            let cw_deg = (angle_deg - 135.0).rem_euclid(360.0);

            let rgb = if dist <= core_r {
                [249, 115, 22] // #F97316 oxide-orange core dot
            } else if (arc_inner..=arc_outer).contains(&dist) && cw_deg <= 270.0 {
                let t = cw_deg / 270.0;
                lerp_rgb([32, 178, 140], [249, 115, 22], t) // #20B28C -> #F97316
            } else if (arc_inner..=arc_outer).contains(&dist) {
                [38, 46, 62]
            } else {
                [22, 27, 36] // #161B24 rounded tile
            };

            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], alpha]);
        }
    }
    rgba
}

/// Builds a DIB entry (40-byte BITMAPINFOHEADER + bottom-up BGRA + bottom-up 1bpp AND mask).
fn build_dib_entry(size: u32, top_down_rgba: &[u8]) -> Vec<u8> {
    let and_stride = size.div_ceil(32) * 4;
    let and_size = and_stride * size;
    let xor_size = size * size * 4;
    let mut dib = Vec::with_capacity(40 + (xor_size + and_size) as usize);

    // BITMAPINFOHEADER (40 bytes)
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&(xor_size + and_size).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // XOR mask: bottom-up BGRA
    for row in (0..size).rev() {
        for col in 0..size {
            let idx = ((row * size + col) * 4) as usize;
            let r = top_down_rgba[idx];
            let g = top_down_rgba[idx + 1];
            let b = top_down_rgba[idx + 2];
            let a = top_down_rgba[idx + 3];
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }

    // AND mask: bottom-up 1bpp padded to 4-byte rows (bit=1 where alpha == 0)
    for row in (0..size).rev() {
        let mut row_bytes = vec![0u8; and_stride as usize];
        for col in 0..size {
            let idx = ((row * size + col) * 4) as usize;
            if top_down_rgba[idx + 3] == 0 {
                row_bytes[(col / 8) as usize] |= 1 << (7 - (col % 8));
            }
        }
        dib.extend_from_slice(&row_bytes);
    }

    dib
}

fn write_multi_size_ico(path: &Path, sizes: &[u32]) -> std::io::Result<()> {
    let entries: Vec<(u32, Vec<u8>)> = sizes
        .iter()
        .map(|&s| (s, build_dib_entry(s, &render_icon_rgba(s))))
        .collect();

    let count = entries.len() as u16;
    let mut ico = Vec::new();
    // ICONDIR
    ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    ico.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6u32 + (entries.len() as u32) * 16;
    for (s, dib) in &entries {
        let dim = if *s >= 256 { 0u8 } else { *s as u8 };
        ico.push(dim); // bWidth
        ico.push(dim); // bHeight
        ico.push(0); // bColorCount
        ico.push(0); // bReserved
        ico.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        ico.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        ico.extend_from_slice(&(dib.len() as u32).to_le_bytes()); // dwBytesInRes
        ico.extend_from_slice(&offset.to_le_bytes()); // dwImageOffset
        offset += dib.len() as u32;
    }

    for (_, dib) in &entries {
        ico.extend_from_slice(dib);
    }

    std::fs::write(path, ico)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let out_dir = std::env::var_os("OUT_DIR").expect("OUT_DIR not set");
        let ico_path = Path::new(&out_dir).join("oxide-ec.ico");
        write_multi_size_ico(&ico_path, &[16, 32, 48, 64, 128])
            .expect("failed to generate oxide-ec.ico");

        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id(ico_path.to_str().expect("non-UTF-8 OUT_DIR"), "1");
        res.compile()
            .expect("failed to compile Windows icon resource");
    }
}
