//! Draws the window: GDI+ for smooth shapes, GDI for text.

use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::sync::Once;

use windows_sys::Win32::Foundation::{HWND, RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::*;

use crate::links::State;
use crate::system::wide;
use crate::view::{self, View, rate};

/// 0xRRGGBB
type Color = u32;

/// Link colours are categorical slots in a fixed order, stepped per theme.
/// Status colours are separate and always come with a word.
pub struct Theme {
    pub dark: bool,
    pub surface: Color,
    grid: Color,
    text: Color,
    muted: Color,
    track: Color,
    series: [Color; 8],
}

pub static DARK: Theme = Theme {
    dark: true,
    surface: 0x191919,
    grid: 0x2e2e2e,
    text: 0xefefef,
    muted: 0x9c9c9c,
    track: 0x3d3d3d,
    series: [0x338ced, 0xe76624, 0x00a888, 0xd28e05, 0xe24d8b, 0x0aac23, 0x9887ef, 0xeb6263],
};
pub static LIGHT: Theme = Theme {
    dark: false,
    surface: 0xffffff,
    grid: 0xebebeb,
    text: 0x191919,
    muted: 0x666666,
    track: 0xc8c8c8,
    series: [0x257de0, 0xf47230, 0x00b894, 0xf2a600, 0xee7fac, 0x008a17, 0x6a4ce2, 0xec4647],
};
const GOOD: Color = 0x0aac23;
const CRITICAL: Color = 0xdc3c3d;
const WHITE: Color = 0xffffff;

impl Theme {
    pub fn current() -> &'static Self {
        if crate::system::dark_mode() { &DARK } else { &LIGHT }
    }

    fn link(&self, slot: usize) -> Color {
        self.series[slot.min(self.series.len() - 1)]
    }
}

/// `a` mixed toward `b` by `t` (0 to 1).
fn blend(a: Color, b: Color, t: f32) -> Color {
    [16, 8, 0].into_iter().fold(0, |mixed, shift| {
        let (x, y) = ((a >> shift & 0xff) as f32, (b >> shift & 0xff) as f32);
        mixed | ((x + (y - x) * t).round() as u32) << shift
    })
}

/// GDI wants 0xBBGGRR.
pub fn colorref(color: Color) -> u32 {
    color.swap_bytes() >> 8
}

// ── Layout ──────────────────────────────────────────────────────────────────

/// Where everything goes. Constants are in pixels at 100 % scaling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    dpi: u32,
    error: bool,
    rows: usize,
}

const WIDTH: i32 = 480;
const LEFT: i32 = 20;
const RIGHT: i32 = WIDTH - LEFT;
const INDENT: i32 = LEFT + 22;
const ROW: i32 = 25;
/// Room around a control for its focus ring.
const RING: i32 = 4;

impl Layout {
    pub fn new(view: &View, dpi: u32) -> Self {
        Self { dpi, error: !view.error.is_empty(), rows: view.rows.len().max(1) }
    }

    fn px(&self, n: i32) -> i32 {
        (n * self.dpi as i32 + 48) / 96
    }

    fn rect(&self, left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left: self.px(left),
            top: self.px(top),
            right: self.px(right),
            bottom: self.px(bottom),
        }
    }

    /// Everything below the header moves down to make room for an error.
    fn below(&self) -> i32 {
        if self.error { 22 } else { 0 }
    }

    fn row(&self, i: usize) -> i32 {
        self.below() + 248 + ROW * i as i32
    }

    pub fn window(&self) -> RECT {
        self.rect(0, 0, WIDTH, self.row(self.rows) + 43)
    }

    pub fn switch(&self) -> RECT {
        self.rect(RIGHT - 44 - RING, 17 - RING, RIGHT + RING, 41 + RING)
    }

    pub fn autostart(&self) -> RECT {
        let top = self.row(self.rows) + 8;
        self.rect(LEFT - RING, top, LEFT + 170, top + 16 + 2 * RING)
    }

    pub fn graph(&self) -> RECT {
        self.rect(LEFT, self.below() + 105, RIGHT, self.below() + 235)
    }

    /// The part of the graph below its label.
    fn plot(&self) -> RECT {
        self.rect(LEFT, self.below() + 123, RIGHT, self.below() + 234)
    }
}

// ── Fonts and text ──────────────────────────────────────────────────────────

struct Font(HFONT);

impl Font {
    fn new(points: i32, weight: u32, dpi: u32) -> Self {
        let height = -(points * dpi as i32 + 36) / 72;
        Self(unsafe {
            CreateFontW(
                height,
                0,
                0,
                0,
                weight as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                wide("Segoe UI").as_ptr(),
            )
        })
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        unsafe { DeleteObject(self.0) };
    }
}

pub struct Fonts {
    title: Font,
    hero: Font,
    side: Font,
    name: Font,
    body: Font,
    small: Font,
    tiny: Font,
}

impl Fonts {
    pub fn new(dpi: u32) -> Self {
        const NORMAL: u32 = 400;
        const SEMIBOLD: u32 = 600;
        Self {
            title: Font::new(13, SEMIBOLD, dpi),
            hero: Font::new(24, SEMIBOLD, dpi),
            side: Font::new(11, NORMAL, dpi),
            name: Font::new(10, SEMIBOLD, dpi),
            body: Font::new(10, NORMAL, dpi),
            small: Font::new(9, NORMAL, dpi),
            tiny: Font::new(8, NORMAL, dpi),
        }
    }
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Right,
}

/// One line of text, centred vertically and cut with "…" if it does not fit.
fn text(hdc: HDC, font: &Font, color: Color, mut area: RECT, align: Align, text: &str) {
    let side = match align {
        Align::Left => DT_LEFT,
        Align::Right => DT_RIGHT,
    };
    let format = side | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;
    unsafe {
        SelectObject(hdc, font.0);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, colorref(color));
        DrawTextW(hdc, wide(text).as_ptr(), -1, &mut area, format);
    }
}

fn text_width(hdc: HDC, font: &Font, text: &str) -> i32 {
    let text = wide(text);
    let mut size = SIZE { cx: 0, cy: 0 };
    unsafe {
        SelectObject(hdc, font.0);
        GetTextExtentPoint32W(hdc, text.as_ptr(), text.len() as i32 - 1, &mut size);
    }
    size.cx
}

fn fill(hdc: HDC, area: &RECT, color: Color) {
    unsafe {
        let brush = CreateSolidBrush(colorref(color));
        FillRect(hdc, area, brush);
        DeleteObject(brush);
    }
}

// ── Smooth shapes ───────────────────────────────────────────────────────────

struct Shapes(*mut GpGraphics);

impl Shapes {
    fn on(hdc: HDC) -> Self {
        static START: Once = Once::new();
        START.call_once(|| {
            let input = GdiplusStartupInput { GdiplusVersion: 1, ..Default::default() };
            let mut token = 0;
            unsafe { GdiplusStartup(&mut token, &input, null_mut()) };
        });
        let mut graphics = null_mut();
        unsafe {
            GdipCreateFromHDC(hdc, &mut graphics);
            GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
            GdipSetPixelOffsetMode(graphics, PixelOffsetModeHalf);
        }
        Self(graphics)
    }

    fn with_brush(&self, color: Color, draw: impl FnOnce(*mut GpBrush)) {
        let mut brush = null_mut();
        unsafe {
            GdipCreateSolidFill(0xff << 24 | color, &mut brush);
            draw(brush.cast());
            GdipDeleteBrush(brush.cast());
        }
    }

    fn with_pen(&self, color: Color, width: f32, draw: impl FnOnce(*mut GpPen)) {
        let mut pen = null_mut();
        unsafe {
            GdipCreatePen1(0xff << 24 | color, width, UnitPixel, &mut pen);
            GdipSetPenLineJoin(pen, LineJoinRound);
            draw(pen);
            GdipDeletePen(pen);
        }
    }

    fn polygon(&self, points: &[PointF], color: Color) {
        self.with_brush(color, |brush| unsafe {
            let count = points.len() as i32;
            GdipFillPolygon(self.0, brush, points.as_ptr(), count, FillModeAlternate);
        });
    }

    fn line(&self, points: &[PointF], color: Color, width: f32) {
        self.with_pen(color, width, |pen| unsafe {
            GdipDrawLines(self.0, pen, points.as_ptr(), points.len() as i32);
        });
    }

    fn circle(&self, centre: PointF, radius: f32, color: Color) {
        let (x, y, size) = (centre.X - radius, centre.Y - radius, radius * 2.0);
        self.with_brush(color, |brush| unsafe {
            GdipFillEllipse(self.0, brush, x, y, size, size);
        });
    }

    fn with_round_path(&self, area: Box, radius: f32, draw: impl FnOnce(*mut GpPath)) {
        let size = radius * 2.0;
        let (right, bottom) = (area.right - size, area.bottom - size);
        let mut path = null_mut();
        unsafe {
            GdipCreatePath(FillModeAlternate, &mut path);
            GdipAddPathArc(path, area.left, area.top, size, size, 180.0, 90.0);
            GdipAddPathArc(path, right, area.top, size, size, 270.0, 90.0);
            GdipAddPathArc(path, right, bottom, size, size, 0.0, 90.0);
            GdipAddPathArc(path, area.left, bottom, size, size, 90.0, 90.0);
            GdipClosePathFigure(path);
            draw(path);
            GdipDeletePath(path);
        }
    }

    fn round(&self, area: Box, radius: f32, color: Color) {
        self.with_round_path(area, radius, |path| {
            self.with_brush(color, |brush| unsafe {
                GdipFillPath(self.0, brush, path);
            });
        });
    }

    fn round_outline(&self, area: Box, radius: f32, color: Color, width: f32) {
        let area = area.inset(width / 2.0);
        self.with_round_path(area, radius - width / 2.0, |path| {
            self.with_pen(color, width, |pen| unsafe {
                GdipDrawPath(self.0, pen, path);
            });
        });
    }
}

impl Drop for Shapes {
    fn drop(&mut self) {
        unsafe { GdipDeleteGraphics(self.0) };
    }
}

#[derive(Clone, Copy)]
struct Box {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl Box {
    fn inset(self, by: f32) -> Self {
        Self {
            left: self.left + by,
            top: self.top + by,
            right: self.right - by,
            bottom: self.bottom - by,
        }
    }
}

impl From<&RECT> for Box {
    fn from(r: &RECT) -> Self {
        Self {
            left: r.left as f32,
            top: r.top as f32,
            right: r.right as f32,
            bottom: r.bottom as f32,
        }
    }
}

fn point(x: f32, y: f32) -> PointF {
    PointF { X: x, Y: y }
}

// ── The window ──────────────────────────────────────────────────────────────

pub struct Painter<'a> {
    pub hdc: HDC,
    pub theme: &'a Theme,
    pub fonts: &'a Fonts,
    pub layout: Layout,
}

impl Painter<'_> {
    /// Everything except the switch and the checkbox, which are real controls.
    pub fn window(&self, view: &View) {
        fill(self.hdc, &self.layout.window(), self.theme.surface);
        self.header(view);
        self.graph(view);
        self.rows(view);
    }

    fn text(&self, font: &Font, color: Color, area: RECT, content: &str) {
        text(self.hdc, font, color, area, Align::Left, content);
    }

    fn text_right(&self, font: &Font, color: Color, area: RECT, content: &str) {
        text(self.hdc, font, color, area, Align::Right, content);
    }

    fn header(&self, view: &View) {
        let (fonts, theme, l) = (self.fonts, self.theme, &self.layout);
        self.text(&fonts.title, theme.text, l.rect(LEFT, 17, 300, 41), "dualnet");
        if l.error {
            let area = l.rect(LEFT, 45, RIGHT, 63);
            self.text(&fonts.small, CRITICAL, area, &view.error);
        }
        let total = view.total();
        let down = format!("↓ {}", rate(total.down));
        let color = if view.on { theme.text } else { theme.muted };
        let mut area = l.rect(LEFT, l.below() + 56, RIGHT, l.below() + 100);
        self.text(&fonts.hero, color, area, &down);
        area.left += text_width(self.hdc, &fonts.hero, &down) + l.px(14);
        area.top += l.px(6);
        self.text(&fonts.side, theme.muted, area, &format!("↑ {}", rate(total.up)));
    }

    fn rows(&self, view: &View) {
        let (fonts, theme, l) = (self.fonts, self.theme, &self.layout);
        if view.rows.is_empty() {
            let area = l.rect(LEFT, l.row(0), RIGHT, l.row(1));
            self.text(&fonts.body, theme.muted, area, "No internet connection found");
        }
        for (i, row) in view.rows.iter().enumerate() {
            let top = l.row(i);
            let cell = |left, right| l.rect(left, top, right, top + ROW);
            let (state, color) = match row.state {
                State::Checking => ("checking", theme.muted),
                State::Online => ("online", GOOD),
                State::Offline => ("offline", CRITICAL),
            };
            fill(self.hdc, &l.rect(LEFT, top + 8, LEFT + 10, top + 18), theme.link(row.slot));
            let dot = l.rect(150, top + 13, 150, top + 13);
            let centre = point(dot.left as f32, dot.top as f32 + 0.5);
            Shapes::on(self.hdc).circle(centre, l.dpi as f32 / 96.0 * 3.0, color);
            self.text(&fonts.name, theme.text, cell(INDENT, 142), &row.name);
            self.text(&fonts.small, color, cell(158, 214), state);
            self.text(&fonts.small, theme.muted, cell(214, 308), &row.ip);
            let (down, up) = (rate(row.rates.down), rate(row.rates.up));
            self.text_right(&fonts.body, theme.text, cell(300, 388), &format!("↓ {down}"));
            self.text_right(&fonts.small, theme.muted, cell(390, RIGHT), &format!("↑ {up}"));
        }
    }

    /// Stacked download rate per link over the last minute.
    fn graph(&self, view: &View) {
        let (fonts, theme, l) = (self.fonts, self.theme, &self.layout);
        let plot = l.plot();
        let line = l.px(1);
        let across = |y: i32| RECT { top: y, bottom: y + line, ..plot };
        let ceiling = view.ceiling();
        fill(self.hdc, &across(plot.top), theme.grid);
        fill(self.hdc, &across((plot.top + plot.bottom) / 2), theme.grid);
        let mut label = l.graph();
        label.bottom = plot.top - l.px(2);
        self.text(&fonts.tiny, theme.muted, label, &rate(ceiling));

        let width = (plot.right - plot.left) as f32;
        let height = (plot.bottom - plot.top) as f32;
        let x = |i: usize| plot.left as f32 + view.position(i) * width;
        let y = |v: u64| plot.bottom as f32 - height * v as f32 / ceiling as f32;
        let mut base = vec![0; view.frames.len()];
        let mut edges = Vec::new();
        let shapes = Shapes::on(self.hdc);
        for slot in view.graph_slots() {
            let color = theme.link(slot);
            let values: Vec<u64> = view.frames.iter().map(|f| view::down(f, slot)).collect();
            let top: Vec<u64> = base.iter().zip(&values).map(|(b, v)| b + v).collect();
            for (from, to) in view::runs(&values) {
                let upper: Vec<PointF> = (from..=to).map(|i| point(x(i), y(top[i]))).collect();
                let lower = (from..=to).rev().map(|i| point(x(i), y(base[i])));
                let area: Vec<PointF> = upper.iter().copied().chain(lower).collect();
                shapes.polygon(&area, blend(color, theme.surface, 0.6));
                edges.push((upper, color));
            }
            base = top;
        }
        // Above every fill, so no line is half covered.
        for (points, color) in edges {
            shapes.line(&points, color, l.px(2) as f32);
        }
        drop(shapes);
        fill(self.hdc, &across(plot.bottom), theme.grid);

        if let Some(frame) = view.pointed() {
            self.pointed(view, frame, x(frame) as i32);
        }
    }

    /// The speeds in one second, next to a line through it.
    fn pointed(&self, view: &View, frame: usize, x: i32) {
        const LINE: i32 = 16;
        const PAD: i32 = 8;
        const GAP: i32 = 10;
        let (fonts, theme, l) = (self.fonts, self.theme, &self.layout);
        let plot = l.plot();
        let speeds = &view.frames[frame];
        let when = match view.frames.len() - 1 - frame {
            0 => "now".to_owned(),
            ago => format!("{ago} s ago"),
        };
        let mut lines = vec![(None, when, String::new())];
        for slot in view.graph_slots() {
            let speed = rate(view::down(speeds, slot));
            lines.push((Some(theme.link(slot)), view.slots[slot].clone(), speed));
        }
        lines.push((None, "Total".to_owned(), rate(view::total(speeds))));

        let measure = |s: &str| text_width(self.hdc, &fonts.small, s);
        let names = lines.iter().map(|line| measure(&line.1)).max().unwrap_or(0);
        let rates = lines.iter().map(|line| measure(&line.2)).max().unwrap_or(0);
        let width = names.min(l.px(150)) + rates + l.px(14 + 16 + 2 * PAD);
        let height = l.px(LINE * lines.len() as i32 + 2 * PAD);
        let fits = x + l.px(GAP) + width <= plot.right;
        let left = if fits { x + l.px(GAP) } else { x - l.px(GAP) - width };
        let top = plot.top + l.px(2);

        let marker = RECT { left: x, right: x + l.px(1), ..plot };
        fill(self.hdc, &marker, theme.muted);
        let outer = RECT { left, top, right: left + width, bottom: top + height };
        let edge = l.px(1);
        let inner = RECT {
            left: left + edge,
            top: top + edge,
            right: outer.right - edge,
            bottom: outer.bottom - edge,
        };
        fill(self.hdc, &outer, theme.track);
        fill(self.hdc, &inner, theme.surface);
        for (i, (swatch, name, speed)) in lines.iter().enumerate() {
            let mut area = RECT {
                left: left + l.px(PAD),
                top: top + l.px(PAD + LINE * i as i32),
                right: outer.right - l.px(PAD),
                bottom: top + l.px(PAD + LINE * (i as i32 + 1)),
            };
            self.text_right(&fonts.small, theme.text, area, speed);
            if let Some(color) = swatch {
                let y = area.top + l.px(4);
                let square =
                    RECT { top: y, right: area.left + l.px(8), bottom: y + l.px(8), ..area };
                fill(self.hdc, &square, *color);
                area.left += l.px(14);
            }
            area.right -= rates + l.px(8);
            let color = if i == 0 { theme.muted } else { theme.text };
            self.text(&fonts.small, color, area, name);
        }
    }

    // ── Controls ────────────────────────────────────────────────────────────

    /// The area inside a control's focus ring, drawing the ring if needed.
    fn control(&self, area: &RECT, radius: f32, focused: bool) -> Box {
        fill(self.hdc, area, self.theme.surface);
        let outer = Box::from(area);
        if focused {
            let width = self.layout.px(2) as f32;
            Shapes::on(self.hdc).round_outline(outer, radius, self.theme.text, width);
        }
        outer.inset(self.layout.px(RING) as f32)
    }

    pub fn switch(&self, area: &RECT, on: bool, focused: bool) {
        let height = (area.bottom - area.top) as f32;
        let pill = self.control(area, height / 2.0, focused);
        let radius = (pill.bottom - pill.top) / 2.0;
        let color = if on { GOOD } else { self.theme.track };
        let x = if on { pill.right - radius } else { pill.left + radius };
        let shapes = Shapes::on(self.hdc);
        shapes.round(pill, radius, color);
        let knob = radius - self.layout.px(3) as f32;
        shapes.circle(point(x, pill.top + radius), knob, WHITE);
    }

    pub fn checkbox(&self, area: &RECT, label: &str, checked: bool, focused: bool) {
        let (theme, l) = (self.theme, &self.layout);
        let inside = self.control(area, l.px(5) as f32, focused);
        let size = inside.bottom - inside.top;
        let square = Box { right: inside.left + size, ..inside };
        let radius = l.px(3) as f32;
        let shapes = Shapes::on(self.hdc);
        if checked {
            shapes.round(square, radius, theme.series[0]);
            let tick = [(0.24, 0.52), (0.43, 0.71), (0.77, 0.32)]
                .map(|(x, y)| point(square.left + x * size, square.top + y * size));
            shapes.line(&tick, WHITE, size / 9.0);
        } else {
            shapes.round_outline(square, radius, theme.muted, l.px(1) as f32);
        }
        drop(shapes);
        let mut words = *area;
        words.left = square.right as i32 + l.px(6);
        self.text(&self.fonts.small, theme.text, words, label);
    }
}

/// Runs `draw` on an off-screen bitmap, then copies it over in one go.
pub(crate) fn buffered(target: HDC, area: &RECT, draw: impl FnOnce(HDC)) {
    let (width, height) = (area.right - area.left, area.bottom - area.top);
    unsafe {
        let hdc = CreateCompatibleDC(target);
        let bitmap = CreateCompatibleBitmap(target, width, height);
        let before = SelectObject(hdc, bitmap);
        SetViewportOrgEx(hdc, -area.left, -area.top, null_mut());
        draw(hdc);
        SetViewportOrgEx(hdc, 0, 0, null_mut());
        BitBlt(target, area.left, area.top, width, height, hdc, 0, 0, SRCCOPY);
        SelectObject(hdc, before);
        DeleteObject(bitmap);
        DeleteDC(hdc);
    }
}

/// Paints a window's invalid area. Call on WM_PAINT.
pub(crate) fn paint(window: HWND, area: &RECT, draw: impl FnOnce(HDC)) {
    let mut paint: PAINTSTRUCT = unsafe { zeroed() };
    let hdc = unsafe { BeginPaint(window, &mut paint) };
    buffered(hdc, area, draw);
    unsafe { EndPaint(window, &paint) };
}

pub(crate) fn redraw(window: HWND, area: Option<&RECT>) {
    let area = area.map_or(null(), |a| a as *const RECT);
    unsafe { InvalidateRect(window, area, 0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blends_colours() {
        assert_eq!(blend(0x000000, 0xffffff, 0.0), 0x000000);
        assert_eq!(blend(0x000000, 0xffffff, 1.0), 0xffffff);
        assert_eq!(blend(0xff0000, 0x0000ff, 0.5), 0x800080);
        assert_eq!(colorref(0x112233), 0x332211);
    }

    #[test]
    fn layout_scales_and_makes_room() {
        let mut view = View::default();
        let plain = Layout::new(&view, 96);
        assert_eq!(plain.window().right, 480);
        assert_eq!(Layout::new(&view, 192).window().right, 960);
        view.error = "Port 8080 is in use".into();
        let with_error = Layout::new(&view, 96);
        assert_eq!(with_error.window().bottom - plain.window().bottom, 22);
        for layout in [plain, with_error] {
            assert!(layout.autostart().bottom <= layout.window().bottom);
            assert!(layout.graph().bottom <= layout.autostart().top);
        }
    }
}
