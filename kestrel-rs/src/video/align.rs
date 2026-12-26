//! How far one picture of a scene has shifted from another.
//!
//! For telling whether a PTZ camera that says it is at home is still looking
//! where it was when home was right. That is a question about *geometry*, so
//! nothing here asks whether two pictures look alike: the same view at noon
//! and at dusk does not. Pictures are reduced to where their edges are, evened
//! out so a bright corner counts no more than a dim one, and slid over each
//! other until the edges line up.
//!
//! **Not knowing is an answer.** Fog, darkness, a blocked lens or a view with
//! nothing in common all give `None`, and so does a match that only part of the
//! picture supports: a parked lorry can move without the camera moving. What
//! is done with a shift is send a camera on a sweep, so a doubtful one is
//! worth nothing.

use image::imageops::FilterType;
use image::GrayImage;

/// Width pictures are compared at. A pixel here is 0.3% of the frame.
const WIDTH: u32 = 320;
/// How much smaller the first, exhaustive look is.
const COARSE: u32 = 4;
/// Share of the frame's height left out at the top and at the bottom, where the
/// camera writes its clock, its name and its logo. Those stay put however the
/// camera points, and would vote for "has not moved".
const OVERLAY: f32 = 0.12;
/// Furthest shift looked for, as a share of each side.
const REACH: f32 = 0.4;
/// Least correlation between the edges of two pictures of the same view.
const LEAST_SCORE: f32 = 0.22;
/// How much better the best shift must be than any that is not its neighbour.
const LEAST_LEAD: f32 = 0.08;
/// How close to its own best a block's fit must be to count as no worse.
const NEAR_TIE: f32 = 0.05;
/// Edge strength, in grey levels, added when evening out: below about this,
/// what is there is compression and sensor noise rather than edges.
const NOISE: f32 = 6.0;
/// A block or picture with less variation than this has no edges to go by.
const LEAST_TEXTURE: f32 = 0.01;

/// Where the scene went between two pictures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shift {
    /// Rightward and downward, both as a share of the frame's *width*, so that
    /// the two can be compared and combined.
    pub dx: f32,
    pub dy: f32,
    /// How well the edges line up at that shift, up to 1.
    pub score: f32,
}

impl Shift {
    /// How far, whichever way, as a share of the frame's width.
    pub fn distance(&self) -> f32 {
        self.dx.hypot(self.dy)
    }
}

/// How far the scene in `now` has moved from where `reference` has it, or
/// `None` when the two cannot be matched with confidence.
pub fn shift(reference: &GrayImage, now: &GrayImage) -> Option<Shift> {
    // Different shapes are different streams or lenses, not a moved camera.
    let shape = |i: &GrayImage| i.width() as f32 / i.height().max(1) as f32;
    if (shape(reference) - shape(now)).abs() > 0.02 * shape(reference) {
        return None;
    }
    let (fine_a, fine_b) = (Edges::of(reference, WIDTH)?, Edges::of(now, WIDTH)?);
    let (a, b) = (fine_a.shrunk(COARSE), fine_b.shrunk(COARSE));

    let whole = a.usable();
    let (at, score, lead) = a.search(&b, whole)?;
    if score < LEAST_SCORE || lead < LEAST_LEAD {
        return None;
    }

    // The parts of the picture have to say so too.
    let (mut asked, mut agreed) = (0, 0);
    for block in whole.blocks() {
        if a.texture(block) < LEAST_TEXTURE || !b.holds(block, at) {
            continue;
        }
        asked += 1;
        if let Some((own, best, _)) = a.search(&b, block) {
            let same = (own.0 - at.0).abs() <= 2 && (own.1 - at.1).abs() <= 2;
            // A block that fits as well here as anywhere does not disagree: with
            // something parked in it, its own favourite is only the best of
            // thousands of poor fits.
            let as_good = || a.correlate(&b, block, at).is_some_and(|here| here >= best - NEAR_TIE);
            if same || as_good() {
                agreed += 1;
            }
        }
    }
    if agreed < 3 || agreed * 2 < asked {
        return None;
    }

    // Then where exactly, at full size.
    let step = COARSE as i32;
    let mut best = ((0, 0), f32::MIN);
    for dy in at.1 * step - step..=at.1 * step + step {
        for dx in at.0 * step - step..=at.0 * step + step {
            if let Some(score) = fine_a.correlate(&fine_b, fine_a.usable(), (dx, dy)) {
                if score > best.1 {
                    best = ((dx, dy), score);
                }
            }
        }
    }
    let ((dx, dy), _) = best;
    Some(Shift { dx: dx as f32 / WIDTH as f32, dy: dy as f32 / WIDTH as f32, score })
}

/// [`shift`] for two JPEGs, as a camera hands them over.
pub fn shift_of_jpegs(reference: &[u8], now: &[u8]) -> Result<Option<Shift>, String> {
    let grey = |jpeg: &[u8]| {
        image::load_from_memory(jpeg).map(|i| i.to_luma8()).map_err(|e| format!("not a picture: {e}"))
    };
    Ok(shift(&grey(reference)?, &grey(now)?))
}

/// Part of a picture: left, top, right, bottom, the last two not included.
#[derive(Debug, Clone, Copy)]
struct Area(i32, i32, i32, i32);

impl Area {
    fn blocks(self) -> impl Iterator<Item = Area> {
        let Area(l, t, r, b) = self;
        let (w, h) = ((r - l) / 3, (b - t) / 3);
        (0..9).map(move |i| {
            let (x, y) = (l + i % 3 * w, t + i / 3 * h);
            Area(x, y, x + w, y + h)
        })
    }

    fn size(self) -> i32 {
        (self.2 - self.0).max(0) * (self.3 - self.1).max(0)
    }
}

/// A picture as the strength of its edges, evened out across the frame.
struct Edges {
    width: i32,
    height: i32,
    at: Vec<f32>,
}

impl Edges {
    fn of(picture: &GrayImage, width: u32) -> Option<Edges> {
        let height = (picture.height() as u64 * width as u64 / picture.width().max(1) as u64) as u32;
        if height < 32 {
            return None;
        }
        let small = image::imageops::resize(picture, width, height, FilterType::Triangle);
        let (w, h) = (width as i32, height as i32);
        let grey = |x: i32, y: i32| small.get_pixel(x.clamp(0, w - 1) as u32, y.clamp(0, h - 1) as u32)[0] as f32;
        let mut strength = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                strength.push((grey(x + 1, y) - grey(x - 1, y)).hypot(grey(x, y + 1) - grey(x, y - 1)));
            }
        }
        let raw = Edges { width: w, height: h, at: strength };
        // Against its surroundings, so a floodlit wall does not outvote the
        // rest of the yard; then softened, so that edges a pixel apart meet.
        let around = raw.blurred(12);
        let even = raw.at.iter().zip(&around.at).map(|(s, m)| s / (m + NOISE)).collect();
        let edges = Edges { width: w, height: h, at: even }.blurred(1);
        (edges.texture(edges.usable()) >= LEAST_TEXTURE).then_some(edges)
    }

    /// Mean over a square reaching `reach` each way.
    fn blurred(&self, reach: i32) -> Edges {
        let pass = |from: &[f32], across: bool| {
            let mut out = vec![0.0; from.len()];
            let (lines, length) = if across { (self.height, self.width) } else { (self.width, self.height) };
            let index = |line: i32, i: i32| if across { line * self.width + i } else { i * self.width + line } as usize;
            for line in 0..lines {
                let mut sums = vec![0.0f32; length as usize + 1];
                for i in 0..length {
                    sums[i as usize + 1] = sums[i as usize] + from[index(line, i)];
                }
                for i in 0..length {
                    let (lo, hi) = ((i - reach).max(0), (i + reach + 1).min(length));
                    out[index(line, i)] = (sums[hi as usize] - sums[lo as usize]) / (hi - lo) as f32;
                }
            }
            out
        };
        Edges { width: self.width, height: self.height, at: pass(&pass(&self.at, true), false) }
    }

    fn shrunk(&self, by: u32) -> Edges {
        let by = by as i32;
        let (width, height) = (self.width / by, self.height / by);
        let mut at = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            for x in 0..width {
                let mut sum = 0.0;
                for v in 0..by {
                    for u in 0..by {
                        sum += self.at[((y * by + v) * self.width + x * by + u) as usize];
                    }
                }
                at.push(sum / (by * by) as f32);
            }
        }
        Edges { width, height, at }
    }

    /// All but the strips the camera writes on.
    fn usable(&self) -> Area {
        let strip = (self.height as f32 * OVERLAY).ceil() as i32;
        Area(0, strip, self.width, self.height - strip)
    }

    /// The part of `area` that is still in the usable picture once moved.
    fn overlap(&self, area: Area, (dx, dy): (i32, i32)) -> Area {
        let u = self.usable();
        Area(area.0.max(u.0 - dx), area.1.max(u.1 - dy), area.2.min(u.2 - dx), area.3.min(u.3 - dy))
    }

    fn holds(&self, area: Area, by: (i32, i32)) -> bool {
        self.overlap(area, by).size() * 4 >= area.size() * 3
    }

    /// Variance over an area.
    fn texture(&self, area: Area) -> f32 {
        let (mut n, mut sum, mut squares) = (0.0f32, 0.0f32, 0.0f32);
        for y in area.1..area.3 {
            for x in area.0..area.2 {
                let v = self.at[(y * self.width + x) as usize];
                n += 1.0;
                sum += v;
                squares += v * v;
            }
        }
        if n == 0.0 { 0.0 } else { squares / n - (sum / n).powi(2) }
    }

    /// Correlation of `area` here with where `by` puts it in `other`; `None`
    /// where too little of it would still be in the picture.
    fn correlate(&self, other: &Edges, area: Area, by: (i32, i32)) -> Option<f32> {
        let seen = other.overlap(area, by);
        if seen.size() * 3 < area.size() {
            return None;
        }
        let (mut n, mut a, mut b, mut aa, mut bb, mut ab) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for y in seen.1..seen.3 {
            let mine = &self.at[(y * self.width + seen.0) as usize..(y * self.width + seen.2) as usize];
            let from = (y + by.1) * other.width + seen.0 + by.0;
            let theirs = &other.at[from as usize..from as usize + mine.len()];
            for (&p, &q) in mine.iter().zip(theirs) {
                let (p, q) = (p as f64, q as f64);
                n += 1.0;
                a += p;
                b += q;
                aa += p * p;
                bb += q * q;
                ab += p * q;
            }
        }
        let spread = ((aa - a * a / n) * (bb - b * b / n)).sqrt();
        (spread > 1e-6).then(|| ((ab - a * b / n) / spread) as f32)
    }

    /// The best shift of `area` within reach, its score, and its lead over the
    /// best shift that is not right beside it.
    fn search(&self, other: &Edges, area: Area) -> Option<((i32, i32), f32, f32)> {
        let (rx, ry) = ((self.width as f32 * REACH) as i32, (self.height as f32 * REACH) as i32);
        let mut found = Vec::new();
        for dy in -ry..=ry {
            for dx in -rx..=rx {
                if let Some(score) = self.correlate(other, area, (dx, dy)) {
                    found.push(((dx, dy), score));
                }
            }
        }
        let &(at, score) = found.iter().max_by(|x, y| x.1.total_cmp(&y.1))?;
        let rival = found
            .iter()
            .filter(|((x, y), _)| (x - at.0).abs() > 4 || (y - at.1).abs() > 4)
            .map(|(_, s)| *s)
            .fold(0.0, f32::max);
        Some((at, score, score - rival))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Repeatable noise: xorshift.
    struct Dice(u64);
    impl Dice {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 32) as u32
        }
        fn below(&mut self, n: i32) -> i32 {
            (self.next() % n as u32) as i32
        }
    }

    fn fill(i: &mut GrayImage, x: i32, y: i32, w: i32, h: i32, grey: u8) {
        for v in y.max(0)..(y + h).min(i.height() as i32) {
            for u in x.max(0)..(x + w).min(i.width() as i32) {
                i.put_pixel(u as u32, v as u32, image::Luma([grey]));
            }
        }
    }

    /// A 640x360 window, at `x`, `y`, on a made-up yard larger than the frame.
    fn view(seed: u64, x: i32, y: i32) -> GrayImage {
        let mut dice = Dice(seed);
        let mut frame = GrayImage::from_pixel(640, 360, image::Luma([110]));
        for _ in 0..260 {
            let (w, h) = (8 + dice.below(90), 8 + dice.below(70));
            let (u, v, grey) = (dice.below(1400) - 400, dice.below(900) - 270, 30 + dice.below(190));
            fill(&mut frame, u - x, v - y, w, h, grey as u8);
        }
        frame
    }

    fn noisy(mut i: GrayImage, seed: u64, by: i32) -> GrayImage {
        let mut dice = Dice(seed);
        for p in i.pixels_mut() {
            p[0] = (p[0] as i32 + dice.below(2 * by + 1) - by).clamp(0, 255) as u8;
        }
        i
    }

    fn close(found: Option<Shift>, x: f32, y: f32) {
        let s = found.expect("a match");
        assert!((s.dx - x / 640.0).abs() < 0.006 && (s.dy - y / 640.0).abs() < 0.006, "{s:?}, wanted {x},{y} of 640");
    }

    #[test]
    fn finds_how_far_the_view_moved() {
        for seed in [7, 99, 1234] {
            let home = view(seed, 0, 0);
            for (x, y) in [(0, 0), (12, 0), (-30, 8), (100, -40), (-200, 0), (0, 70)] {
                // Looking further right moves the scene left.
                close(shift(&home, &view(seed, x, y)), -x as f32, -y as f32);
            }
        }
    }

    #[test]
    fn light_and_noise_are_not_movement() {
        let home = view(7, 0, 0);
        let mut dusk = home.clone();
        for (x, _, p) in dusk.enumerate_pixels_mut() {
            // Dimmer, flatter, and lit from one side.
            p[0] = (p[0] as f32 * (0.25 + 0.3 * x as f32 / 640.0) + 12.0) as u8;
        }
        close(shift(&home, &noisy(dusk, 5, 6)), 0.0, 0.0);
    }

    #[test]
    fn something_moving_in_the_view_is_not_the_camera_moving() {
        let mut home = view(7, 0, 0);
        let mut now = home.clone();
        // A lorry, a quarter of the frame across, parked somewhere else.
        for (picture, x) in [(&mut home, 60), (&mut now, 330)] {
            fill(picture, x, 120, 170, 130, 240);
            fill(picture, x + 15, 140, 60, 40, 20);
            fill(picture, x + 90, 140, 60, 70, 60);
        }
        close(shift(&home, &now), 0.0, 0.0);
    }

    /// The clock and the logo do not move with the scene, and must not hold
    /// the answer at zero.
    #[test]
    fn what_the_camera_writes_on_the_picture_is_ignored() {
        let write = |mut i: GrayImage, seed: u64| {
            let mut dice = Dice(seed);
            for x in (10..620).step_by(12) {
                fill(&mut i, x, 8, 4 + dice.below(5), 22, 255);
                fill(&mut i, x, 330, 7, 22, 255);
            }
            i
        };
        let (home, now) = (write(view(7, 0, 0), 1), write(view(7, 60, 0), 2));
        close(shift(&home, &now), -60.0, 0.0);
        close(shift(&home, &write(view(7, 0, 0), 3)), 0.0, 0.0);
    }

    #[test]
    fn says_nothing_when_it_cannot_tell() {
        let home = view(7, 0, 0);
        let flat = GrayImage::from_pixel(640, 360, image::Luma([90]));
        assert_eq!(shift(&home, &flat), None, "fog, or a covered lens");
        assert_eq!(shift(&flat, &flat), None, "nothing to go by at all");
        assert_eq!(shift(&home, &noisy(GrayImage::from_pixel(640, 360, image::Luma([8])), 3, 8)), None, "the dark");
        for seed in 20..32 {
            assert_eq!(shift(&home, &view(seed, 0, 0)), None, "another place entirely ({seed})");
        }
        assert_eq!(shift(&home, &image::imageops::resize(&home, 640, 480, FilterType::Triangle)), None, "another shape");
    }

    /// A fence looks the same one post along: any of several shifts would do.
    #[test]
    fn a_repeating_view_is_not_guessed_at() {
        let fence = |x: i32| {
            let mut i = GrayImage::from_pixel(640, 360, image::Luma([60]));
            for post in -10..30 {
                fill(&mut i, post * 64 - x, 0, 20, 360, 200);
            }
            i
        };
        assert_eq!(shift(&fence(0), &fence(30)), None);
    }

    #[test]
    fn reads_jpegs_and_says_when_it_was_not_given_one() {
        let jpeg = |i: GrayImage| {
            let mut out = std::io::Cursor::new(Vec::new());
            i.write_to(&mut out, image::ImageFormat::Jpeg).unwrap();
            out.into_inner()
        };
        close(shift_of_jpegs(&jpeg(view(7, 0, 0)), &jpeg(view(7, 40, 0))).unwrap(), -40.0, 0.0);
        assert!(shift_of_jpegs(b"{}", b"{}").is_err());
    }
}
