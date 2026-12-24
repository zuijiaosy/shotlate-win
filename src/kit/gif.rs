//! Streaming GIF89a, matching the Mac encoder's changed rectangles and cumulative timing.
use super::image::RgbaImage;
use std::collections::HashMap;
use std::io::{self, Write};
use std::time::Duration;

pub const MAX_BYTES: usize = 200 << 20;
pub const MAX_DURATION: Duration = Duration::from_secs(60);
pub const FPS: u32 = 15;

pub fn dimensions(width: u32, height: u32, dpi_scale: f32) -> (u32, u32) {
    let scale = (1.0 / dpi_scale.max(1.0)).min((1920.0 * 1200.0 / (width as f32 * height as f32)).sqrt());
    (((width as f32 * scale).round() as u32).max(1), ((height as f32 * scale).round() as u32).max(1))
}

pub struct Encoder<W: Write> {
    writer: W,
    previous: Option<RgbaImage>,
    pending: Vec<u8>,
    codec: Option<gif::Encoder<Vec<u8>>>,
    written_cs: u64,
    size: usize,
    pub frames: usize,
}

impl<W: Write> Encoder<W> {
    pub fn new(writer: W) -> Self {
        Self { writer, previous: None, pending: vec![], codec: None, written_cs: 0, size: 0, frames: 0 }
    }

    /// False means the next frame would exceed the limit. The pending frame can still be finalized.
    pub fn add(&mut self, image: RgbaImage, elapsed: Duration) -> io::Result<bool> {
        let (w, h) = (image.width, image.height);
        if w == 0 || h == 0 || w > 65535 || h > 65535 || image.data.len() != w as usize * h as usize * 4 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "GIF 帧尺寸无效"));
        }
        let (x, y, width, height) = if let Some(prev) = &self.previous {
            if (w, h) != (prev.width, prev.height) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "GIF 帧尺寸发生变化"));
            }
            let Some(rect) = changed(&image, prev) else { return Ok(true) };
            rect
        } else {
            let mut codec = gif::Encoder::new(Vec::new(), w as u16, h as u16, &[]).map_err(io::Error::other)?;
            codec.set_repeat(gif::Repeat::Infinite).map_err(io::Error::other)?;
            self.writer.write_all(codec.get_ref())?;
            self.size = codec.get_ref().len();
            codec.get_mut().clear();
            self.codec = Some(codec);
            (0, 0, w, h)
        };
        let mut colors = Vec::with_capacity((width * height) as usize);
        for row in y..y + height {
            for col in x..x + width {
                let i = (row as usize * w as usize + col as usize) * 4;
                let rgb = &image.data[i..i + 3];
                let same = self.previous.as_ref().is_some_and(|p| &p.data[i..i + 3] == rgb);
                colors.push(if same { None } else { Some([rgb[0], rgb[1], rgb[2]]) });
            }
        }
        let (palette, indices) = palette(&colors);
        let frame = gif::Frame {
            left: x as u16,
            top: y as u16,
            width: width as u16,
            height: height as u16,
            dispose: gif::DisposalMethod::Keep,
            transparent: Some(0),
            palette: Some(palette.into_iter().flatten().collect()),
            buffer: indices.into(),
            ..Default::default()
        };
        let codec = self.codec.as_mut().ok_or_else(|| io::Error::other("GIF 编码器未初始化"))?;
        codec.write_frame(&frame).map_err(io::Error::other)?;
        let data = std::mem::take(codec.get_mut());
        if self.size + self.pending.len() + data.len() + 1 > MAX_BYTES {
            return Ok(false);
        }
        self.flush_frame(elapsed)?;
        self.pending = data;
        self.previous = Some(image);
        self.frames += 1;
        Ok(true)
    }

    fn flush_frame(&mut self, elapsed: Duration) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let end = (elapsed.as_secs_f64() * 100.0).round() as u64;
        let delay = end.saturating_sub(self.written_cs).clamp(2, 65535) as u16;
        // Only the delay of the graphic control extension is unknown until the next distinct frame.
        if self.pending.len() < 8 || !self.pending.starts_with(&[0x21, 0xf9, 4]) {
            return Err(io::Error::other("GIF 帧控制块无效"));
        }
        self.pending[4..6].copy_from_slice(&delay.to_le_bytes());
        self.writer.write_all(&self.pending)?;
        self.size += self.pending.len();
        self.written_cs += delay as u64;
        Ok(())
    }

    pub fn finish(mut self, elapsed: Duration) -> io::Result<W> {
        if self.frames == 0 {
            return Err(io::Error::other("没有录到画面"));
        }
        self.flush_frame(elapsed)?;
        if let Some(mut codec) = self.codec.take() {
            codec.get_mut().clear();
            self.writer.write_all(&codec.into_inner().map_err(io::Error::other)?)?;
        }
        self.writer.flush()?;
        Ok(self.writer)
    }
}

fn changed(image: &RgbaImage, prev: &RgbaImage) -> Option<(u32, u32, u32, u32)> {
    let (mut left, mut top, mut right, mut bottom) = (image.width, image.height, 0, 0);
    let stride = image.width as usize * 4;
    for (y, (a, b)) in image.data.chunks_exact(stride).zip(prev.data.chunks_exact(stride)).enumerate() {
        if a == b {
            continue;
        }
        let mut pixels = a.chunks_exact(4).zip(b.chunks_exact(4));
        let Some(x) = pixels.position(|(a, b)| a[..3] != b[..3]) else { continue };
        let last = pixels.rposition(|(a, b)| a[..3] != b[..3]).map_or(x, |n| n + x + 1);
        left = left.min(x as u32);
        right = right.max(last as u32 + 1);
        top = top.min(y as u32);
        bottom = y as u32 + 1;
    }
    if bottom == 0 { None } else { Some((left, top, right - left, bottom - top)) }
}

type Rgb = [u8; 3];

fn palette(pixels: &[Option<Rgb>]) -> (Vec<Rgb>, Vec<u8>) {
    // Reserve transparent index zero for unchanged pixels in the bounding rectangle.
    let mut palette = vec![[0; 3]];
    let mut lookup = HashMap::new();
    let mut indices = Vec::with_capacity(pixels.len());
    for &p in pixels {
        let Some(color) = p else {
            indices.push(0);
            continue;
        };
        if let Some(&i) = lookup.get(&color) {
            indices.push(i);
        } else {
            if palette.len() == 256 {
                return median_cut(pixels);
            }
            let i = palette.len() as u8;
            palette.push(color);
            lookup.insert(color, i);
            indices.push(i);
        }
    }
    (palette, indices)
}

fn median_cut(pixels: &[Option<Rgb>]) -> (Vec<Rgb>, Vec<u8>) {
    fn bucket([r, g, b]: Rgb) -> usize {
        ((r as usize >> 3) << 10) | ((g as usize >> 3) << 5) | (b as usize >> 3)
    }
    let mut histogram = vec![[0u64; 4]; 32768];
    for &rgb in pixels.iter().flatten() {
        let h = &mut histogram[bucket(rgb)];
        h[3] += 1;
        for i in 0..3 {
            h[i] += rgb[i] as u64;
        }
    }
    let channel = |n: usize, shift: u32| (n >> shift) & 31;
    let describe = |ids: Vec<usize>| {
        let weight: u64 = ids.iter().map(|&i| histogram[i][3]).sum();
        let (spread, axis) = [0, 5, 10]
            .map(|shift| {
                let (mut lo, mut hi) = (31, 0);
                for &id in &ids {
                    let v = channel(id, shift);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
                (hi - lo, shift)
            })
            .into_iter()
            .max()
            .unwrap();
        (ids, axis, weight, weight * (spread as u64 + 1))
    };
    let mut boxes = vec![describe((0..histogram.len()).filter(|&n| histogram[n][3] > 0).collect())];
    while boxes.len() < 255 {
        let Some((i, _)) = boxes.iter().enumerate().filter(|(_, b)| b.0.len() > 1).max_by_key(|(_, b)| b.3) else { break };
        let (mut ids, axis, total, _) = boxes.swap_remove(i);
        ids.sort_unstable_by_key(|&id| channel(id, axis));
        let mut sum = 0;
        let mut cut = 0;
        while cut + 1 < ids.len() && sum + histogram[ids[cut]][3] <= total / 2 {
            sum += histogram[ids[cut]][3];
            cut += 1;
        }
        let right = ids.split_off(cut.max(1));
        boxes.push(describe(ids));
        boxes.push(describe(right));
    }
    let mut lookup = vec![0u8; 32768];
    let mut palette = vec![[0; 3]];
    for (ids, _, weight, _) in boxes {
        let mut sums = [0u64; 3];
        for id in ids {
            lookup[id] = palette.len() as u8;
            for i in 0..3 {
                sums[i] += histogram[id][i];
            }
        }
        palette.push(sums.map(|v| ((v + weight / 2) / weight) as u8));
    }
    (palette, pixels.iter().map(|p| p.map_or(0, |rgb| lookup[bucket(rgb)])).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas_and_timing() {
        let mut e = Encoder::new(Vec::new());
        let mut image = RgbaImage::filled(200, 100, [20, 30, 40, 255]);
        e.add(image.clone(), Duration::ZERO).unwrap();
        e.add(image.clone(), Duration::from_millis(100)).unwrap();
        image.data[24..28].copy_from_slice(&[255, 0, 0, 255]);
        e.add(image, Duration::from_millis(420)).unwrap();
        assert_eq!(e.frames, 2);
        let bytes = e.finish(Duration::from_millis(650)).unwrap();
        assert_eq!(&bytes[..6], b"GIF89a");
        let frames: Vec<_> = bytes.windows(4).enumerate().filter(|(_, a)| *a == [0x21, 0xf9, 4, 5]).map(|(i, _)| &bytes[i..]).collect();
        assert_eq!(frames[0][4], 42);
        assert_eq!(frames[1][4], 23);
        assert_eq!(&frames[1][9..17], &[6, 0, 0, 0, 1, 0, 1, 0]);
        assert_eq!(bytes.last(), Some(&0x3b));
        let mut options = gif::DecodeOptions::new();
        options.set_color_output(gif::ColorOutput::RGBA);
        let mut decoder = options.read_info(bytes.as_slice()).unwrap();
        assert_eq!(decoder.read_next_frame().unwrap().unwrap().delay, 42);
        let change = decoder.read_next_frame().unwrap().unwrap();
        assert_eq!((change.left, change.top, change.width, change.height), (6, 0, 1, 1));
        assert_eq!(&change.buffer[..], &[255, 0, 0, 255]);
        assert!(decoder.read_next_frame().unwrap().is_none());
    }

    #[test]
    fn size_limit_keeps_the_last_complete_frame() {
        let mut e = Encoder::new(Vec::new());
        let first = RgbaImage::filled(120, 80, [54, 190, 28, 255]);
        assert!(e.add(first, Duration::ZERO).unwrap());
        e.size = MAX_BYTES - e.pending.len() - 1;
        assert!(!e.add(RgbaImage::filled(120, 80, [90, 180, 240, 255]), Duration::from_millis(100)).unwrap());
        let data = e.finish(Duration::from_millis(100)).unwrap();
        let mut decoder = gif::DecodeOptions::new().read_info(&data[..]).unwrap();
        assert_eq!(decoder.read_next_frame().unwrap().unwrap().delay, 10);
        assert!(decoder.read_next_frame().unwrap().is_none());
    }

    #[test]
    fn bounded_palette_and_dimensions() {
        let pixels = (0..65536).map(|i| Some([i as u8, (i >> 8) as u8, 17])).collect::<Vec<_>>();
        let (colors, indices) = palette(&pixels);
        assert_eq!(colors.len(), 256);
        assert!(indices.iter().all(|&i| i > 0 && colors[i as usize][2] == 17));
        assert_eq!(dimensions(3200, 1800, 2.0), (1600, 900));
        assert_eq!(dimensions(3840, 2400, 1.0), (1920, 1200));
        assert!(Encoder::new(Vec::new()).finish(Duration::ZERO).is_err());
    }
}
