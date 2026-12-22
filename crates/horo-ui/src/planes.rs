//! Pictures as Android's cameras hand them over (YUV_420_888: three planes,
//! padded rows, U and V either apart or interleaved), copied into the I420
//! frames the rest of horo takes: turned upright, in a video's range of
//! levels and, when they're bigger than anyone needs, thinned out.

use horo_rtc::video::Frame;

/// One picture, borrowed for as long as the copy takes.
pub struct Planes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub uv_stride: usize,
    /// From one U (or V) to the next: 2 when they're interleaved.
    pub uv_step: usize,
    /// Where the picture starts in its buffer, and its size.
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
    /// Levels run from 0 to 255 (a JPEG's), not from 16 to 235 (a video's).
    pub full_range: bool,
}

impl Planes<'_> {
    /// The picture turned `turn` degrees clockwise (a multiple of 90), every
    /// second, third… pixel of it if its longer side is over `max`. `None`
    /// when the planes are too short for the size they claim.
    pub fn upright(&self, turn: u32, max: usize) -> Option<Frame> {
        let every = self.width.max(self.height).div_ceil(max.max(2)).max(1);
        // Even, so each U and V covers four whole pixels.
        let (w, h) = (self.width / every & !1, self.height / every & !1);
        if w == 0 || h == 0 {
            return None;
        }
        let (out_w, out_h) = if turn % 180 == 90 { (h, w) } else { (w, h) };
        let mut data = vec![0u8; w * h * 3 / 2];
        let (y, uv) = data.split_at_mut(w * h);
        let (u, v) = uv.split_at_mut(w * h / 4);
        copy(self.y, self.top * self.y_stride + self.left, self.y_stride, 1, every, (w, h), turn, y)?;
        let start = self.top / 2 * self.uv_stride + self.left / 2 * self.uv_step;
        copy(self.u, start, self.uv_stride, self.uv_step, every, (w / 2, h / 2), turn, u)?;
        copy(self.v, start, self.uv_stride, self.uv_step, every, (w / 2, h / 2), turn, v)?;
        if self.full_range {
            y.iter_mut().for_each(|y| *y = VIDEO_LUMA[*y as usize]);
            uv.iter_mut().for_each(|c| *c = VIDEO_CHROMA[*c as usize]);
        }
        Some(Frame { width: out_w as u32, height: out_h as u32, data })
    }
}

/// Full-range levels as a video has them: 0 to 255 squeezed into 16 to 235
/// for brightness, and into 16 to 240 around 128 for colour.
const VIDEO_LUMA: [u8; 256] = squeezed(16 * 255, 219);
const VIDEO_CHROMA: [u8; 256] = squeezed(128 * 255 - 128 * 224, 224);

const fn squeezed(offset: usize, range: usize) -> [u8; 256] {
    let mut table = [0; 256];
    let mut level = 0;
    while level < 256 {
        table[level] = ((offset + level * range + 127) / 255) as u8;
        level += 1;
    }
    table
}

/// Copy one plane: `size` samples of it from `start`, taking every `every`th
/// one each way, turned as it's written out.
#[allow(clippy::too_many_arguments)]
fn copy(from: &[u8], start: usize, stride: usize, step: usize, every: usize, (w, h): (usize, usize), turn: u32, to: &mut [u8]) -> Option<()> {
    let (across, down) = (step * every, stride * every);
    if start + (h - 1) * down + (w - 1) * across >= from.len() {
        return None;
    }
    if turn % 360 == 0 && across == 1 {
        for (row, line) in to.chunks_exact_mut(w).enumerate() {
            let at = start + row * down;
            line.copy_from_slice(&from[at..at + w]);
        }
        return Some(());
    }
    // Which sample comes first, and how far to the next one along the row
    // being written and to the first of the next row.
    let (right, bottom) = ((w - 1) * across, (h - 1) * down);
    let (across, down) = (across as isize, down as isize);
    let (first, along, next, line) = match turn % 360 {
        90 => (start + bottom, -down, across, h),
        180 => (start + bottom + right, -across, -down, w),
        270 => (start + right, down, -across, h),
        _ => (start, across, down, w),
    };
    for (row, line) in to.chunks_exact_mut(line).enumerate() {
        let mut at = first as isize + row as isize * next;
        for out in line {
            *out = from[at as usize];
            at += along;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4×2 picture in a wider buffer, U and V interleaved:
    /// ```text
    /// 1 2 3 4      U 10 11   V 20 21
    /// 5 6 7 8
    /// ```
    fn picture(turn: u32) -> Frame {
        let y = [1, 2, 3, 4, 0, 0, 5, 6, 7, 8];
        let uv = [10, 20, 11, 21];
        let planes = Planes { y: &y, u: &uv[..3], v: &uv[1..], y_stride: 6, uv_stride: 6, uv_step: 2, left: 0, top: 0, width: 4, height: 2, full_range: false };
        planes.upright(turn, 1280).unwrap()
    }

    #[test]
    fn pictures_are_turned_upright() {
        let as_it_is = picture(0);
        assert_eq!((as_it_is.width, as_it_is.height), (4, 2));
        assert_eq!(as_it_is.data, [1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 20, 21]);
        let clockwise = picture(90);
        assert_eq!((clockwise.width, clockwise.height), (2, 4));
        assert_eq!(clockwise.data, [5, 1, 6, 2, 7, 3, 8, 4, 10, 11, 20, 21]);
        assert_eq!(picture(180).data, [8, 7, 6, 5, 4, 3, 2, 1, 11, 10, 21, 20]);
        assert_eq!(picture(270).data, [4, 8, 3, 7, 2, 6, 1, 5, 11, 10, 21, 20]);
    }

    #[test]
    fn big_pictures_are_thinned_and_padding_left_out() {
        // 8×4 in a 10×6 buffer, one row and two columns in; each Y is its place.
        let y: Vec<u8> = (0..60).collect();
        let (u, v) = ([7u8; 15], [9u8; 15]);
        let planes = Planes { y: &y, u: &u, v: &v, y_stride: 10, uv_stride: 5, uv_step: 1, left: 2, top: 1, width: 8, height: 4, full_range: false };
        let small = planes.upright(0, 4).unwrap();
        assert_eq!((small.width, small.height), (4, 2));
        assert_eq!(small.y(), [12, 14, 16, 18, 32, 34, 36, 38]);
        assert_eq!((small.u(), small.v()), (&[7u8, 7][..], &[9u8, 9][..]));
    }

    #[test]
    fn a_full_range_picture_gets_a_videos_levels() {
        let planes = Planes { y: &[0, 255, 128, 64], u: &[0], v: &[255], y_stride: 2, uv_stride: 1, uv_step: 1, left: 0, top: 0, width: 2, height: 2, full_range: true };
        assert_eq!(planes.upright(0, 1280).unwrap().data, [16, 235, 126, 71, 16, 240]);
        assert_eq!(VIDEO_CHROMA[128], 128, "no colour stays no colour");
    }

    #[test]
    fn a_picture_shorter_than_it_claims_is_refused() {
        let planes = Planes { y: &[0; 7], u: &[0; 2], v: &[0; 2], y_stride: 4, uv_stride: 2, uv_step: 1, left: 0, top: 0, width: 4, height: 2, full_range: false };
        assert!(planes.upright(0, 1280).is_none());
        assert!(planes.upright(90, 1280).is_none());
    }
}
