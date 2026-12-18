//! FreeHand meter.py (MIT, Copyright (c) Microsoft Corporation), sampled at the terminal's paint time.
use super::super::{Palette, render::blend};
use super::Notice;
use ratatui_core::{
    buffer::Buffer,
    style::{Color, Modifier},
};

pub(in crate::terminal) const ROWS: usize = 4;
const FPS: f64 = 30.;
const TRAVEL: f64 = 10.;
const WAIT: f64 = 60.;
const ARM: f64 = 16.;
const GO: f64 = 30.;
const HIT: f64 = 44.;
const END: f64 = 90.;
const HOLD: f64 = 45.;
const TOTAL: f64 = 2. * TRAVEL + WAIT + END + HOLD;
pub(super) const SECONDS: f64 = TOTAL / FPS;
const WHITE: Color = Color::Rgb(255, 255, 255);

// Fixed motion samples from meter.Slam (Python Random(44)) avoid an RNG in the render loop.
// Each spark has horizontal and vertical velocity, lifetime and start delay, in keyframe units.
const SPARKS: [(f64, f64, f64, f64); 24] = [
    (-1.2552475240, 0.1375673498, 27.7925858637, 0.5299969326),
    (0.1080947682, 0.1162512115, 15.8664085351, 0.0264168777),
    (0.8030086149, 0.2046025657, 29.8318865660, 2.0805307843),
    (-0.9257256214, 0.1500566686, 25.0609540546, 0.9783596179),
    (1.7568727201, 0.1481022349, 23.8755192946, 0.3360294814),
    (0.7215648607, 0.0575235714, 29.3427719254, 0.3231505962),
    (-1.5260878645, -0.2592917689, 14.5600532704, 1.1576365403),
    (-2.0591879510, 0.0500851448, 17.0174906409, 0.7750406060),
    (0.0092939353, 0.1229799935, 24.7794691277, 2.4501163217),
    (-0.6530978206, 0.0467067789, 25.4172796839, 2.2111380513),
    (-0.6628914477, -0.1616523777, 27.2877070273, 1.8916746107),
    (-1.2609049189, -0.1353679243, 17.7321838717, 1.3667175023),
    (0.4691843381, -0.2794502640, 19.5345178385, 2.4588418671),
    (0.3825251195, -0.1028379416, 16.5163080703, 0.6694395143),
    (1.8177271657, 0.0282758249, 24.3486462302, 1.6296050612),
    (1.2057400131, -0.0068418073, 17.1847512012, 0.3345575488),
    (-1.0501649235, 0.2795354109, 23.7076322695, 0.1778175831),
    (-0.6620010277, 0.0499629777, 23.9694052308, 0.3674687179),
    (0.7087347485, 0.2525751538, 27.3688782460, 1.8589112308),
    (-0.4491780090, 0.2698618424, 18.3527854770, 0.0202177413),
    (-0.2579978927, 0.2884081153, 24.0236049507, 0.5778863324),
    (1.0490773484, -0.2773411862, 18.4699820856, 2.8827926959),
    (-0.0592410254, 0.1267314241, 22.1957525910, 2.5948211876),
    (-1.2170690122, -0.1490415060, 21.8024175245, 0.8524159154),
];
const SHAKE: [f64; 8] = [
    -0.292685186386,
    -0.729998673971,
    1.242457844648,
    -0.474091981351,
    0.154105050932,
    -1.385971275703,
    -0.007882979972,
    -0.820743159330,
];

#[derive(Clone, Copy)]
struct Cell {
    ch: char,
    fg: Color,
    bg: Color,
    bold: bool,
}

impl Cell {
    fn new(ch: char, fg: Color) -> Self {
        Self {
            ch,
            fg,
            bg: Color::Reset,
            bold: false,
        }
    }

    fn bold(mut self, bold: bool) -> Self {
        self.bold = bold;
        self
    }
}

#[derive(Default)]
struct Light {
    heat: f64,
    head: f64,
    trail: f64,
    glint: f64,
    freed: f64,
}

impl Light {
    fn bar(&self, cells: &mut [Cell], pct: f64, p: Palette, block: bool) {
        let n = cells.len();
        let mut edge = pct / 100. * n as f64;
        if block && pct > 0.25 {
            edge = edge.max(0.125);
        }
        let filled = if block {
            edge.ceil() as usize
        } else {
            (edge.round() as usize).max(usize::from(pct >= 0.5))
        }
        .min(n);
        for (k, cell) in cells.iter_mut().enumerate() {
            let at = k as f64 + 0.5;
            let d = at - edge;
            let toward = (at / edge.max(1.)).min(1.);
            let mut fill = blend(p.accent, WHITE, self.heat * (0.2 + 0.65 * toward * toward));
            if k + 1 == filled && self.head > 0.02 {
                fill = blend(fill, WHITE, self.head);
            }
            let mut track = p.rule;
            if self.trail > 0.5 && d > 0. && d < self.trail {
                let hot = blend(p.accent, WHITE, 0.55 + self.heat * 0.4);
                track = blend(track, hot, (1. - d / self.trail).powf(1.1));
            } else if (k as f64) < self.freed && d > 0. {
                track = blend(
                    track,
                    p.accent,
                    0.4 * (1. - d / (2_f64).max((self.freed - edge) * 0.7)),
                );
            }
            let glint = self.glint * (1. - d.abs() / 4.).max(0.);
            if glint > 0.05 {
                fill = blend(fill, WHITE, glint);
                if !block {
                    track = blend(track, WHITE, glint);
                }
            }
            *cell = if block {
                let eighths = ((edge - k as f64).clamp(0., 1.) * 8.).round_ties_even() as usize;
                match eighths {
                    0 => Cell::new('█', track),
                    8 => Cell::new('█', fill),
                    _ => Cell {
                        bg: track,
                        ..Cell::new([' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'][eighths], fill)
                    },
                }
            } else {
                Cell::new('━', if k < filled { fill } else { track })
            };
        }
    }
}

pub(super) struct Slam {
    from: f64,
    to: f64,
    top_speed: f64,
    pub notice: Notice,
}

impl Slam {
    pub fn new(from: f64, to: f64, notice: Notice) -> Self {
        let mut slam = Self {
            from,
            to,
            top_speed: 1.,
            notice,
        };
        let peak = (GO as usize..=HIT as usize)
            .map(|i| slam.speed(i as f64))
            .fold(0., f64::max);
        if peak > 0. {
            slam.top_speed = peak;
        }
        slam
    }

    fn edge(&self, f: f64) -> f64 {
        let pull = 2.5_f64.min((100. - self.from) / 2.);
        if f < ARM {
            self.from
        } else if f < GO {
            self.from + pull * (1. - (1. - (f - ARM) / (GO - ARM)).powi(3))
        } else if f < HIT {
            self.from + pull + (self.to - self.from - pull) * ((f - GO) / (HIT - GO)).powi(4)
        } else {
            let t = f - HIT;
            (self.to + 2.6 * (-t / 5.).exp() * (t * 0.8).sin()).max(0.)
        }
    }

    fn speed(&self, f: f64) -> f64 {
        (self.edge(f) - self.edge(f - 1.)).abs()
    }

    fn light(&self, f: f64, n: f64) -> Light {
        if f >= HIT {
            let t = f - HIT;
            let fade = (1. - t / (END - HIT - 6.)).max(0.);
            return Light {
                heat: fade * (-t / 14.).exp(),
                head: fade * (-t / 5.).exp(),
                glint: if t < 9. { (-t / 2.2).exp() } else { 0. },
                ..Light::default()
            };
        }
        let speed = self.speed(f) / self.top_speed;
        let pull = ((f - ARM) / (GO - ARM)).clamp(0., 1.);
        let span = (self.from / self.to.max(0.1) - 1.).max(0.01);
        Light {
            heat: if f < GO {
                0.12 * pull
            } else {
                ((self.from / self.edge(f).max(self.to).max(0.1) - 1.) / span).max(0.12)
            },
            head: 0.3 * pull + 0.7 * (speed * 1.5).min(1.),
            trail: (0.5 * n).min(speed * n * 0.6),
            freed: if f >= GO { self.from / 100. * n } else { 0. },
            glint: 0.,
        }
    }

    fn label(&self, row: &mut [Cell], f: f64, p: Palette, hot: Color) -> usize {
        if f >= HIT {
            let result = self.notice.line(row.len());
            let title = result.split_once(" · ").unwrap().0;
            // The stage has one label row; only scrollback can wrap a very long token count.
            let result = if result.chars().count() > row.len() {
                title
            } else {
                result
            };
            let title_end = title.chars().count();
            for (i, (cell, ch)) in row.iter_mut().zip(result.chars()).enumerate() {
                *cell = if i == 1 {
                    Cell::new(ch, blend(p.text, hot, (-(f - HIT) / 4.).exp())).bold(f - HIT < 12.)
                } else {
                    Cell::new(
                        ch,
                        if (title_end..title_end + 3).contains(&i) {
                            p.dim
                        } else {
                            p.text
                        },
                    )
                    .bold((3..title_end).contains(&i))
                };
            }
            return result.chars().count();
        }
        let secs = (f + TRAVEL + WAIT) / FPS;
        let pulse = 0.5 - 0.5 * (std::f64::consts::TAU * secs / 1.2).cos();
        let ch = ['◇', '◈', '◆'][((pulse * 3.) as usize).min(2)];
        row[1] = Cell::new(ch, blend(p.dim, hot, 0.2 + 0.8 * pulse)).bold(pulse > 0.66);
        let len = self.notice.doing.len() as f64 + 8.;
        let period = (len / 9.).max(3.);
        let center = secs % period / period * len - 4.;
        for (i, (cell, ch)) in row[3..]
            .iter_mut()
            .zip(self.notice.doing.chars())
            .enumerate()
        {
            let lit = (1. - (i as f64 - center).abs() / 5.).max(0.).powf(1.2);
            *cell = Cell::new(ch, blend(p.dim, hot, 0.9 * lit));
        }
        self.notice.doing.len() + 3
    }

    fn stage(
        &self,
        g: f64,
        width: usize,
        origin: (usize, usize),
        block: bool,
        p: Palette,
    ) -> [Vec<Cell>; ROWS] {
        let f = g - TRAVEL - WAIT;
        let blank = Cell::new(' ', Color::Reset);
        let mut rows = std::array::from_fn(|_| vec![blank; width]);
        if width < 8 {
            return rows;
        }
        let n = origin.1.min(width - 6);
        let u = (g.min(TOTAL - g) / TRAVEL).clamp(0., 1.);
        let ease = u * u * (3. - 2. * u);
        let x = (origin.0 as f64 + (10. - origin.0 as f64) * ease).round_ties_even() as usize;
        let x = x.min(width - n - 6);
        let hot = if matches!(p.text, Color::Rgb(0..=127, ..)) {
            p.text
        } else {
            WHITE
        };
        let label = self.label(&mut rows[1], f, p, hot);
        let pct = if f >= END + HOLD {
            self.to
        } else {
            self.edge(f)
        };
        let light = self.light(f, n as f64);
        if x >= 8 {
            for (cell, ch) in rows[2][x - 8..].iter_mut().zip("context".chars()) {
                *cell = Cell::new(ch, p.dim);
            }
        }
        light.bar(&mut rows[2][x..x + n], pct, p, block);
        for (cell, ch) in rows[2][x + n + 1..]
            .iter_mut()
            .zip(format!("{:>3}%", pct.round_ties_even() as usize).chars())
        {
            *cell = Cell::new(ch, blend(p.dim, hot, light.heat)).bold(light.heat > 0.3);
        }
        let t = f - HIT;
        if (0.0..33.).contains(&t) {
            let tip = x as f64 + self.to / 100. * n as f64;
            sparks(&mut rows, tip, t, label + 1, p, hot);
            if let Some(shake) = SHAKE.get(t as usize) {
                let shift = (shake * (-t / 3.5).exp()).round_ties_even();
                for row in &mut rows {
                    if shift > 0. {
                        row.rotate_right(1);
                        row[0] = blank;
                    } else if shift < 0. {
                        row.rotate_left(1);
                        row[width - 1] = blank;
                    }
                }
            }
        }
        rows
    }

    pub fn draw(
        &self,
        out: &mut [Buffer],
        width: usize,
        origin: (usize, usize),
        block: bool,
        p: Palette,
        progress: f64,
    ) {
        let rows = self.stage(progress * TOTAL, width, origin, block, p);
        for (dest, row) in out.iter_mut().zip(rows) {
            for (cell, spark) in dest.content.iter_mut().zip(row) {
                cell.set_char(spark.ch).set_fg(spark.fg).set_bg(spark.bg);
                cell.modifier.set(Modifier::BOLD, spark.bold);
            }
        }
    }
}

fn sparks(
    rows: &mut [Vec<Cell>; ROWS],
    tip: f64,
    time: f64,
    label_end: usize,
    p: Palette,
    hot: Color,
) {
    let width = rows[0].len();
    let mut glow = vec![0.; width * ROWS];
    for (vx, vy, life, delay) in SPARKS {
        let t = time - delay;
        if t < 0.5 || t > life {
            continue;
        }
        for (back, dim) in [(0., 1.), (1., 0.5), (2., 0.22)] {
            let age = t - back;
            if age < 0. {
                continue;
            }
            let distance = (1. - 0.86_f64.powf(age)) / 0.14;
            let y = 2.5 + vy * distance + 0.006 * age * age;
            let col = (tip + vx * distance).trunc();
            if y < 0. || y >= ROWS as f64 || col < 0. || col >= width as f64 {
                continue;
            }
            let (r, c) = (y as usize, col as usize);
            let cell = &mut rows[r][c];
            let at = &mut glow[r * width + c];
            let lit = (1. - t / life) * dim;
            if lit <= *at || (cell.ch != ' ' && *at == 0.) || (r == 1 && c < label_end) {
                continue;
            }
            *at = lit;
            let ch = if y.fract() < 0.36 {
                '˙'
            } else if y.fract() < 0.64 {
                '·'
            } else {
                '.'
            };
            let fg = blend(
                blend(p.rule, p.accent, 0.4),
                blend(p.accent, hot, lit),
                0.3 + 0.7 * lit,
            );
            *cell = Cell::new(ch, fg).bold(lit > 0.7);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESULT: &str = " ◆ The model edited its own context · 90.0K → ≈20.0K tokens (-78%)";

    fn text(row: &[Cell]) -> String {
        row.iter()
            .map(|cell| cell.ch)
            .collect::<String>()
            .trim_end()
            .into()
    }

    #[test]
    fn keyframes_match_pinned_meter_for_travel_shimmer_flash_sparks_and_return() {
        let slam = Slam::new(
            90.,
            20.,
            Notice::new("model_edit", "90.0K → ≈20.0K tokens (-78%)"),
        );
        let dark = Palette::new(Some("dark"), None);
        let frame = |g| slam.stage(g, 96, (56, 24), false, dark);
        // Pinned meter.stage(Slam(.9,.2,...,start=0),96,p,(56,24),g/30,'wide').
        assert_eq!(text(&frame(0.)[2]).find("context"), Some(48));
        assert_eq!(
            text(&frame(10.)[1]),
            " ◈ The model is editing its own context"
        );
        assert_eq!(
            text(&frame(100.)[2]),
            format!("  context {}  92%", "━".repeat(24))
        );
        let falling = frame(110.5);
        assert!(text(&falling[2]).ends_with("70%"));
        assert_eq!(falling[2][26].fg, Color::Rgb(233, 227, 255));
        assert_eq!(falling[2][30].fg, Color::Rgb(127, 124, 143));
        let hit = frame(114.);
        assert_eq!(text(&hit[1]), RESULT);
        assert_eq!(hit[1][1].fg, WHITE);
        assert_eq!(hit[2][14].fg, WHITE);
        assert!(hit[2][38].bold);
        let shake = frame(116.);
        assert_eq!(text(&shake[1]), format!(" {RESULT}"));
        assert_eq!(text(&shake[3]), "              ˙");
        assert!(text(&shake[2]).ends_with("22%"));
        assert_eq!(text(&frame(121.)[3]), "         ·˙˙..˙˙˙·˙  ˙·");
        assert_eq!(text(&frame(214.)[2]).find("context"), Some(47));
        assert_eq!(text(&frame(TOTAL)[2]).find("context"), Some(48));
    }

    #[test]
    fn compaction_stage_preserves_bold_title_and_uses_the_same_width_as_scrollback() {
        let notice = Notice::new("compaction", "90.0K → ≈13.5K tokens (-85%)");
        let slam = Slam::new(90., 13.5, notice);
        let p = Palette::new(Some("dark"), None);
        let frame = |g, width| slam.stage(g, width, (56, 24), false, p);
        assert_eq!(text(&frame(10., 80)[1]), " ◈ Compacting context");
        for (width, title) in [(80, "Context compacted"), (48, "Compacted")] {
            let rows = frame(150., width);
            let label = &rows[1];
            assert_eq!(
                text(label),
                format!(" ◆ {title} · 90.0K → ≈13.5K tokens (-85%)")
            );
            assert_eq!(text(label), slam.notice.line(width));
            assert!(label[3..3 + title.len()].iter().all(|cell| cell.bold));
            assert!(label[3 + title.len()..].iter().all(|cell| !cell.bold));
        }
        assert_eq!(text(&frame(150., 32)[1]), " ◆ Compacted");
    }

    #[test]
    fn light_theme_blocks_fit_resized_terminals_and_use_a_dark_diamond() {
        let light = Palette::new(Some("light"), None);
        let slam = Slam::new(
            10.,
            93.,
            Notice::new("edit", "10.0K → ≈93.0K tokens (+830%)"),
        );
        let rows = slam.stage(114., 82, (60, 16), true, light);
        assert_eq!(rows[1][1].fg, light.text);
        assert!(rows[2].iter().any(|c| c.bg != Color::Reset));
        for width in 0..=96 {
            for g in [0., 12., 44., 115., 118., 120., 214.] {
                for row in slam.stage(g, width, (60, 16), true, light) {
                    assert_eq!(row.len(), width);
                }
            }
        }
    }
}
