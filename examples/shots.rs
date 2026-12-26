//! Draws the README pictures with demo traffic:
//! `cargo run --example shots -- docs`

use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::ptr::null_mut;

use dualnet::draw::{DARK, Fonts, LIGHT, Layout, Painter, Theme};
use dualnet::links::State;
use dualnet::system::wide;
use dualnet::view::{HISTORY, Rates, Row, View};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::*;
use windows_sys::core::GUID;

const DPI: u32 = 192;
const PNG: GUID = GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);

fn main() {
    let folder = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "docs".into()));
    std::fs::create_dir_all(&folder).unwrap();
    let mut view = demo();
    let save = |name: &str, theme, view: &View| shoot(theme, view, folder.join(name));
    save("dark.png", &DARK, &view);
    save("light.png", &LIGHT, &view);
    view.pointer = Some(0.62);
    save("hover.png", &DARK, &view);

    // Not in the README: the states that are hard to reach by hand.
    let mut empty = View::default();
    empty.error = "Port 8080 is in use".into();
    save("state-error.png", &LIGHT, &empty);
    empty.error.clear();
    for (i, state) in [State::Checking, State::Offline, State::Online].into_iter().enumerate() {
        empty.rows.push(Row {
            name: ["Ethernet", "Local Area Connection* 10", "vEthernet"][i].into(),
            ip: "192.168.100.100".into(),
            state,
            slot: i,
            rates: Rates { down: 1023 << 10, up: 999 << 20 },
        });
    }
    empty.push(vec![(0, 0)]);
    save("state-rows.png", &DARK, &empty);
}

fn demo() -> View {
    let mut view = View::default();
    view.on = true;
    let (ethernet, wifi) = (view.slot("Ethernet"), view.slot("Wi-Fi"));
    let mb = |n: f32| (n * 1_048_576.0) as u64;
    let mut last = (0, 0);
    for i in 0..HISTORY - 2 {
        let t = i as f32;
        let wave = |a: f32, b: f32| (t * a).sin() * 0.2 + (t * b).sin() * 0.12;
        let first = (3.6 + wave(0.35, 1.7)) * (t / 5.0).min(1.0);
        let second = (1.7 + wave(0.21, 1.1)) * ((t - 14.0) / 6.0).clamp(0.0, 1.0);
        last = (mb(first), mb(second));
        view.push(vec![(ethernet, last.0), (wifi, last.1)]);
    }
    let row = |name: &str, ip: &str, slot, down| Row {
        name: name.into(),
        ip: ip.into(),
        state: State::Online,
        slot,
        rates: Rates { down, up: down / 45 },
    };
    view.rows = vec![
        row("Ethernet", "192.168.1.20", ethernet, last.0),
        row("Wi-Fi", "192.168.43.15", wifi, last.1),
    ];
    view
}

fn shoot(theme: &Theme, view: &View, path: PathBuf) {
    let layout = Layout::new(view, DPI);
    let fonts = Fonts::new(DPI);
    let size = layout.window();
    unsafe {
        let hdc = CreateCompatibleDC(null_mut());
        let mut info: BITMAPINFO = zeroed();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = size.right;
        info.bmiHeader.biHeight = -size.bottom;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 24;
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(hdc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let before = SelectObject(hdc, bitmap);
        let painter = Painter { hdc, theme, fonts: &fonts, layout };
        painter.window(view);
        painter.switch(&layout.switch(), view.on, false);
        painter.checkbox(&layout.autostart(), "Start with Windows", view.on, !view.on);
        SelectObject(hdc, before);

        let mut image = null_mut();
        GdipCreateBitmapFromHBITMAP(bitmap, null_mut(), &mut image);
        let file = wide(path.to_str().unwrap());
        let status = GdipSaveImageToFile(image.cast(), file.as_ptr(), &PNG, null_mut());
        assert_eq!(status, 0, "cannot save {}", path.display());
        GdipDisposeImage(image.cast());
        DeleteObject(bitmap);
        DeleteDC(hdc);
    }
    println!("{}", path.display());
}
