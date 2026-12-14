//! Bakes a key's look into a PNG. Icons are `ph:<name>` from the embedded Phosphor set, or `.svg` and
//! `.png` files; relative paths resolve against the config.
use crate::config::{Crop, LabelPosition, Visual, HOLD_STEPS};
use anyhow::{anyhow, Context, Result};
use resvg::tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform};
use resvg::usvg;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

const SIZE: u32 = 196;
/// The firmware gives the wide cell this width when it shows an image.
const WIDE_WIDTH: u32 = 458;
const ICONS: &str = include_str!("../assets/phosphor.tsv");
pub const LIBRARY_PREFIX: &str = "ph:";

/// Every embedded icon as (name, inner SVG). Names end in `-bold` or `-fill`.
pub fn library() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&str, &str>> = OnceLock::new();
    MAP.get_or_init(|| ICONS.lines().filter_map(|line| line.split_once('\t')).collect())
}
const ICON_BOX: f32 = 100.0;
const MAX_CACHED: usize = 512;
const LABEL_FONT: &str = r#"font-family="Segoe UI, sans-serif" font-weight="600""#;
const LABEL_SIZE: f32 = 27.0;
/// A label shrinks this far, at most, to fit in two lines.
const LABEL_MIN_SIZE: f32 = 19.0;
/// Clear of the key's edge and the hold ring, counting the outline round the letters.
const LABEL_MARGIN: f32 = 15.0;

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub struct Renderer {
    options: usvg::Options<'static>,
    dir: PathBuf,
    cache: HashMap<(Visual, bool), Vec<u8>>,
}

impl Renderer {
    pub fn new(dir: PathBuf) -> Self {
        let mut options = usvg::Options::default();
        options.fontdb_mut().load_system_fonts();
        Self { options, dir, cache: HashMap::new() }
    }

    pub fn forget_images(&mut self) {
        self.cache.clear();
    }

    pub fn png(&mut self, visual: &Visual, wide: bool) -> Result<&[u8]> {
        let key = (visual.clone(), wide);
        if !self.cache.contains_key(&key) {
            let png = self.draw(visual, wide)?;
            // A plugin can draw something new every time, so this must not grow forever.
            if self.cache.len() >= MAX_CACHED {
                self.cache.clear();
            }
            self.cache.insert(key.clone(), png);
        }
        Ok(&self.cache[&key])
    }

    fn svg(&self, source: &str, canvas: &mut Pixmap, transform: Transform) -> Result<usvg::Size> {
        let tree = usvg::Tree::from_str(source, &self.options)?;
        resvg::render(&tree, transform, &mut canvas.as_mut());
        Ok(tree.size())
    }

    fn href(&self, file: &str) -> String {
        escape(&self.dir.join(file).to_string_lossy()).replace('"', "&quot;")
    }

    /// The picture stretched over a unit square, of which the crop is shown in the given box. The
    /// editor keeps the crop at the box's shape, so nothing ends up squashed.
    fn cropped(&self, file: &str, Crop([x, y, w, h]): Crop, place: &str) -> String {
        format!(
            r#"<svg {place} viewBox="{x} {y} {w} {h}" preserveAspectRatio="none"><image href="{}" width="1" height="1" preserveAspectRatio="none"/></svg>"#,
            self.href(file)
        )
    }

    fn icon(&self, visual: &Visual, canvas: &mut Pixmap, y: f32) -> Result<()> {
        let path = self.dir.join(&visual.icon);
        let x = (canvas.width() as f32 - ICON_BOX) / 2.0;
        let named = visual.icon.strip_prefix(LIBRARY_PREFIX);
        if named.is_some() || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("svg")) {
            let source = match named {
                Some(name) => {
                    let inner = library().get(name).ok_or_else(|| anyhow!("no icon named {name}"))?;
                    format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" width="256" height="256" fill="currentColor">{inner}</svg>"#)
                }
                None => std::fs::read_to_string(&path).with_context(|| path.display().to_string())?,
            };
            let source = source.replace("currentColor", &visual.color);
            let tree = usvg::Tree::from_str(&source, &self.options)?;
            let scale = ICON_BOX / tree.size().width().max(tree.size().height());
            let at = Transform::from_translate(x, y).pre_scale(scale, scale);
            resvg::render(&tree, at, &mut canvas.as_mut());
        } else if let Some(crop) = visual.icon_crop {
            let place = format!(r#"x="{x}" y="{y}" width="{ICON_BOX}" height="{ICON_BOX}""#);
            let source = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="{}" height="{SIZE}">{}</svg>"#,
                canvas.width(),
                self.cropped(&visual.icon, crop, &place)
            );
            self.svg(&source, canvas, Transform::identity())?;
        } else {
            let image = Pixmap::load_png(&path).with_context(|| path.display().to_string())?;
            let scale = ICON_BOX / image.width().max(image.height()) as f32;
            let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
            let at = Transform::from_translate(x, y).pre_scale(scale, scale);
            canvas.draw_pixmap(0, 0, image.as_ref(), &paint, at, None);
        }
        Ok(())
    }

    fn label_width(&self, line: &str, size: f32) -> f32 {
        let source = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><text {LABEL_FONT} font-size="{size}">{}</text></svg>"#,
            escape(line)
        );
        usvg::Tree::from_str(&source, &self.options).map_or(0.0, |tree| tree.root().bounding_box().width())
    }

    /// The label broken at spaces into lines that fit across `room`, and the font size that lets
    /// it fit in two lines, or as many as the label's own line breaks ask for.
    fn wrap(&self, label: &str, room: f32) -> (Vec<String>, f32) {
        let max_lines = label.lines().count().max(2);
        let mut size = LABEL_SIZE;
        loop {
            let mut lines = Vec::new();
            for paragraph in label.lines() {
                let mut line = String::new();
                for word in paragraph.split_whitespace() {
                    let longer = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
                    if line.is_empty() || self.label_width(&longer, size) <= room {
                        line = longer;
                    } else {
                        lines.push(std::mem::replace(&mut line, word.to_string()));
                    }
                }
                lines.push(line);
            }
            let fits = lines.len() <= max_lines && lines.iter().all(|l| self.label_width(l, size) <= room);
            if fits || size <= LABEL_MIN_SIZE {
                return (lines, size);
            }
            size -= 1.0;
        }
    }

    /// A plugin's picture, centred and scaled to fit.
    fn plugin_svg(&self, source: &str, canvas: &mut Pixmap) -> Result<()> {
        let tree = usvg::Tree::from_str(source, &self.options)?;
        let (w, h) = (canvas.width() as f32, canvas.height() as f32);
        let scale = (w / tree.size().width()).min(h / tree.size().height());
        let (x, y) = ((w - tree.size().width() * scale) / 2.0, (h - tree.size().height() * scale) / 2.0);
        resvg::render(&tree, Transform::from_translate(x, y).pre_scale(scale, scale), &mut canvas.as_mut());
        Ok(())
    }

    fn draw(&self, v: &Visual, wide: bool) -> Result<Vec<u8>> {
        let width = if wide { WIDE_WIDTH } else { SIZE };

        let mut canvas = Pixmap::new(width, SIZE).ok_or_else(|| anyhow!("canvas"))?;
        let (lines, size) = if v.label.is_empty() { (Vec::new(), LABEL_SIZE) } else { self.wrap(&v.label, width as f32 - 2.0 * LABEL_MARGIN) };
        let leading = size * 1.1;
        let extra = leading * lines.len().saturating_sub(1) as f32;
        // (first label baseline, icon top). The icon moves out of the label's way, except in the
        // middle, where the label sits on the icon.
        let (label_y, icon_y) = match (v.label.is_empty(), v.label_position) {
            (true, _) | (false, LabelPosition::Middle) => (108.0 - extra / 2.0, 48.0),
            (false, LabelPosition::Top) => (40.0, 66.0 + extra / 2.0),
            (false, LabelPosition::Bottom) => (178.0 - extra, 30.0 - extra / 2.0),
        };
        // The black outline keeps white text readable over icons and pictures.
        let text = (!v.label.is_empty()).then(|| {
            let rows: String = lines
                .iter()
                .enumerate()
                .map(|(i, line)| {
                    format!(
                        r##"<text x="{}" y="{}" text-anchor="middle" {LABEL_FONT} font-size="{size}" fill="#ffffff" stroke="#000000" stroke-width="6" stroke-linejoin="round" paint-order="stroke">{}</text>"##,
                        width / 2,
                        label_y + leading * i as f32,
                        escape(line)
                    )
                })
                .collect();
            format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{SIZE}">{rows}</svg>"#)
        });
        let big = (!v.big.is_empty()).then(|| {
            format!(
                r##"<text x="{}" y="118" text-anchor="middle" font-family="Segoe UI, sans-serif" font-size="64" font-weight="700" fill="{}">{}</text>"##,
                width / 2,
                v.color,
                escape(&v.big)
            )
        });
        // usvg reads PNG, JPEG, GIF and WebP, and skips a file it cannot load.
        let image = (!v.image.is_empty()).then(|| match v.image_crop {
            Some(crop) => self.cropped(&v.image, crop, &format!(r#"width="{width}" height="{SIZE}""#)),
            None => format!(
                r#"<image href="{}" width="100%" height="100%" preserveAspectRatio="xMidYMid slice"/>"#,
                self.href(&v.image)
            ),
        });
        let background = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{SIZE}"><rect width="100%" height="100%" fill="{}"/>{}</svg>"#,
            v.background,
            image.as_deref().unwrap_or("")
        );
        self.svg(&background, &mut canvas, Transform::identity())?;
        if !v.svg.is_empty() {
            // A plugin's mistake should not take the whole page down with it.
            if let Err(e) = self.plugin_svg(&v.svg, &mut canvas) {
                eprintln!("plugin picture: {e:#}");
            }
        }
        if let Some(big) = big {
            let writing = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{SIZE}">{big}</svg>"#);
            self.svg(&writing, &mut canvas, Transform::identity())?;
        }

        if !v.icon.is_empty() {
            // A missing icon should not take the whole page down with it.
            if let Err(e) = self.icon(v, &mut canvas, icon_y) {
                eprintln!("icon {}: {e:#}", v.icon);
            }
        }
        // After the icon, so a label in the middle is drawn on top of it.
        if let Some(text) = text {
            self.svg(&text, &mut canvas, Transform::identity())?;
        }
        if v.progress > 0 {
            // Stroke a dash along the rectangle, which starts at the top left going clockwise.
            const INSET: f32 = 7.0;
            const RADIUS: f32 = 24.0;
            let (w, h) = (width as f32 - INSET * 2.0, SIZE as f32 - INSET * 2.0);
            let perimeter = 2.0 * (w + h) - 8.0 * RADIUS + std::f32::consts::TAU * RADIUS;
            // The last frame is a plain outline, so no gap can remain where the dash starts.
            let dash = match v.progress {
                HOLD_STEPS.. => String::new(),
                step => format!(r#"stroke-dasharray="{} {perimeter}""#, perimeter * step as f32 / HOLD_STEPS as f32),
            };
            let border = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{SIZE}"><rect x="{INSET}" y="{INSET}" width="{w}" height="{h}" rx="{RADIUS}" fill="none" stroke="{}" stroke-width="12" {dash}/></svg>"#,
                v.color
            );
            self.svg(&border, &mut canvas, Transform::identity())?;
        }
        Ok(canvas.encode_png()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixmap(png: &[u8]) -> Pixmap {
        Pixmap::decode_png(png).unwrap()
    }

    #[test]
    fn a_plugin_picture_fills_the_key_and_a_broken_one_leaves_the_background() {
        let mut r = Renderer::new(std::env::temp_dir());
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="98" height="98"><rect width="98" height="98" fill="#ff0000"/></svg>"##;
        let v = Visual { svg: svg.into(), background: "#000000".into(), ..Default::default() };
        assert_eq!(pixmap(r.png(&v, false).unwrap()).pixel(190, 190).unwrap().red(), 255);
        let wide = pixmap(r.png(&v, true).unwrap());
        assert_eq!(wide.pixel(229, 98).unwrap().red(), 255);
        assert_eq!(wide.pixel(10, 98).unwrap().red(), 0, "kept in shape and centred");
        let broken = Visual { svg: "<svg".into(), ..v };
        assert_eq!(pixmap(r.png(&broken, false).unwrap()).pixel(98, 98).unwrap().red(), 0);
    }

    #[test]
    fn draws_icon_and_escaped_label() {
        let dir = std::env::temp_dir().join("openulanzi-render-test");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("i.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="currentColor"><rect width="24" height="24"/></svg>"#,
        )
        .unwrap();
        let mut r = Renderer::new(dir);
        let v = Visual {
            label: "A&B <1>".into(),
            icon: "i.svg".into(),
            color: "#ff0000".into(),
            background: "#000000".into(),
            ..Default::default()
        };
        let image = pixmap(r.png(&v, false).unwrap());
        assert_eq!((image.width(), image.height()), (196, 196));
        let center = image.pixel(98, 80).unwrap();
        assert_eq!((center.red(), center.green(), center.blue()), (255, 0, 0), "currentColor uses the key colour");
        let text_row = (0..196).any(|x| image.pixel(x, 170).unwrap().green() > 128);
        assert!(text_row, "label must render, so a system font was found");
    }

    #[test]
    fn label_goes_where_the_deck_can_show_it() {
        let mut r = Renderer::new(std::env::temp_dir());
        let mut at = |label_position| {
            let v = Visual {
                label: "HHHH".into(),
                label_position,
                icon: "ph:square-fill".into(),
                color: "#ff0000".into(),
                background: "#000000".into(),
                ..Default::default()
            };
            pixmap(r.png(&v, false).unwrap())
        };
        let white = |p: resvg::tiny_skia::PremultipliedColorU8| p.red() > 200 && p.green() > 200;
        let white_in = |image: &Pixmap, rows: std::ops::Range<u32>| rows.clone().any(|y| (0..196).any(|x| white(image.pixel(x, y).unwrap())));

        let top = at(LabelPosition::Top);
        assert!(white_in(&top, 18..42), "label near the top");
        assert!(!white_in(&top, 150..196), "nothing at the bottom");
        assert_eq!(top.pixel(98, 150).unwrap().red(), 255, "icon moved down below the label");

        let bottom = at(LabelPosition::Bottom);
        assert!(white_in(&bottom, 155..180) && !white_in(&bottom, 0..40));

        let middle = at(LabelPosition::Middle);
        assert!(white_in(&middle, 85..110), "label drawn over the icon");
        let outlined = (85..115).any(|y| (40..156).any(|x| {
            let p = middle.pixel(x, y).unwrap();
            p.red() < 40 && p.green() < 40 && p.alpha() == 255
        }));
        assert!(outlined, "a dark outline separates the label from the red icon");
    }

    #[test]
    fn a_long_label_wraps_inside_the_margins() {
        let mut r = Renderer::new(std::env::temp_dir());
        let v = Visual { label: "Toggle Microphone Mute Everywhere".into(), background: "#000000".into(), ..Default::default() };
        let image = pixmap(r.png(&v, false).unwrap());
        let lit = |xs: std::ops::Range<u32>, ys: std::ops::Range<u32>| ys.clone().any(|y| xs.clone().any(|x| image.pixel(x, y).unwrap().green() > 128));
        assert!(!lit(0..10, 0..196) && !lit(186..196, 0..196), "nothing runs off the sides");
        assert!(lit(0..196, 120..150) && lit(0..196, 155..185), "two lines above the bottom edge");
    }

    #[test]
    fn library_icons_render_in_the_key_colour() {
        assert!(library().len() > 3000);
        let mut r = Renderer::new(std::env::temp_dir());
        let v = Visual { icon: "ph:square-fill".into(), color: "#00ff00".into(), background: "#000000".into(), ..Default::default() };
        let image = pixmap(r.png(&v, false).unwrap());
        assert_eq!(image.pixel(98, 98).unwrap().green(), 255);
    }

    #[test]
    fn hold_border_grows_clockwise_from_the_top_left() {
        let mut r = Renderer::new(std::env::temp_dir());
        let visual = |progress| Visual { color: "#ff0000".into(), background: "#000000".into(), progress, ..Default::default() };
        let half = pixmap(r.png(&visual(HOLD_STEPS / 2), false).unwrap());
        assert_eq!(half.pixel(98, 7).unwrap().red(), 255, "top edge is drawn");
        assert_eq!(half.pixel(188, 98).unwrap().red(), 255, "right edge is drawn");
        assert_eq!(half.pixel(7, 98).unwrap().red(), 0, "left edge is not yet");
        let full = pixmap(r.png(&visual(HOLD_STEPS), false).unwrap());
        assert_eq!(full.pixel(7, 98).unwrap().red(), 255, "all the way round");
        assert_eq!(full.pixel(32, 7).unwrap().red(), 255, "closing the loop where it began");
    }

    #[test]
    fn big_text_draws_in_the_middle() {
        let mut r = Renderer::new(std::env::temp_dir());
        let v = Visual { big: "1/2".into(), color: "#ffffff".into(), background: "#000000".into(), ..Default::default() };
        let image = pixmap(r.png(&v, false).unwrap());
        assert!((40..156).any(|x| image.pixel(x, 96).unwrap().red() > 128));
    }

    #[test]
    fn background_image_fills_the_key_under_the_label() {
        let dir = std::env::temp_dir().join("openulanzi-bg-test");
        std::fs::create_dir_all(&dir).unwrap();
        let mut red = Pixmap::new(40, 20).unwrap();
        red.fill(resvg::tiny_skia::Color::from_rgba8(255, 0, 0, 255));
        red.save_png(dir.join("a & b.png")).unwrap();
        let mut r = Renderer::new(dir);
        let v = Visual { image: "a & b.png".into(), label: "x".into(), background: "#000000".into(), ..Default::default() };
        let image = pixmap(r.png(&v, false).unwrap());
        let corner = image.pixel(2, 2).unwrap();
        assert_eq!((corner.red(), corner.green()), (255, 0), "covers the key, cropping the sides");
        let missing = Visual { image: "missing.jpg".into(), background: "#000000".into(), ..Default::default() };
        assert!(r.png(&missing, false).is_ok());
    }

    #[test]
    fn crops_pick_the_part_of_a_picture_shown() {
        let dir = std::env::temp_dir().join("openulanzi-crop-test");
        std::fs::create_dir_all(&dir).unwrap();
        // Left half red, right half blue.
        let mut halves = Pixmap::new(40, 20).unwrap();
        halves.fill(resvg::tiny_skia::Color::from_rgba8(0, 0, 255, 255));
        let red = resvg::tiny_skia::Rect::from_xywh(0.0, 0.0, 20.0, 20.0).unwrap();
        let paint = resvg::tiny_skia::Paint { shader: resvg::tiny_skia::Shader::SolidColor(resvg::tiny_skia::Color::from_rgba8(255, 0, 0, 255)), ..Default::default() };
        halves.fill_rect(red, &paint, Transform::identity(), None);
        halves.save_png(dir.join("halves.png")).unwrap();
        let mut r = Renderer::new(dir);
        let right = Some(Crop([0.5, 0.0, 0.5, 1.0]));
        let v = Visual { image: "halves.png".into(), image_crop: right, background: "#000000".into(), ..Default::default() };
        let image = pixmap(r.png(&v, false).unwrap());
        assert_eq!(image.pixel(20, 98).unwrap().blue(), 255, "the left edge shows the right half");
        let v = Visual { icon: "halves.png".into(), icon_crop: right, background: "#000000".into(), ..Default::default() };
        let image = pixmap(r.png(&v, false).unwrap());
        let center = image.pixel(98, 98).unwrap();
        assert_eq!((center.red(), center.blue()), (0, 255), "the icon shows only the right half");
    }

    #[test]
    fn wide_uses_the_full_cell_and_bad_icon_is_survivable() {
        let mut r = Renderer::new(std::env::temp_dir());
        let v = Visual {
            icon: "does-not-exist.png".into(),
            color: "#ffffff".into(),
            background: "#102030".into(),
            ..Default::default()
        };
        let image = pixmap(r.png(&v, true).unwrap());
        assert_eq!((image.width(), image.height()), (458, 196));
        assert_eq!(image.pixel(190, 10).unwrap().blue(), 0x30);
    }
}
