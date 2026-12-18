//! Synchronize the native Windows caption without replacing window decorations.

use gpui::{Decorations, Rgba, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_TEXT_COLOR,
        DWMWINDOWATTRIBUTE,
    },
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        WindowsAndMessaging::{SystemParametersInfoW, SPI_GETHIGHCONTRAST},
    },
};

pub(crate) fn sync(window: &Window, background: Rgba, foreground: Rgba) {
    if !matches!(window.window_decorations(), Decorations::Server) {
        return;
    }
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = handle.hwnd.get() as HWND;

    // Leave accessibility and unsupported Windows versions to DWM.
    let (background, foreground) = if use_system_colors() {
        (DWMWA_COLOR_DEFAULT, DWMWA_COLOR_DEFAULT)
    } else {
        (colorref(background), colorref(foreground))
    };
    if set_color(hwnd, DWMWA_CAPTION_COLOR, background)
        && !set_color(hwnd, DWMWA_TEXT_COLOR, foreground)
    {
        // Don't leave a custom background paired with an unknown text color.
        set_color(hwnd, DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT);
        set_color(hwnd, DWMWA_TEXT_COLOR, DWMWA_COLOR_DEFAULT);
    }
}

fn use_system_colors() -> bool {
    let mut contrast = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: SPI_GETHIGHCONTRAST writes a HIGHCONTRASTW of the provided size.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            (&mut contrast as *mut HIGHCONTRASTW).cast(),
            0,
        )
    };
    ok == 0 || contrast.dwFlags & HCF_HIGHCONTRASTON != 0
}

fn set_color(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: u32) -> bool {
    // SAFETY: the HWND comes from the live GPUI window on its UI thread;
    // these two DWM attributes take a COLORREF (u32) for the call's duration.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attribute as u32,
            (&value as *const u32).cast(),
            size_of::<u32>() as u32,
        ) >= 0
    }
}

fn colorref(color: Rgba) -> u32 {
    let channel = |n: f32| (n.clamp(0.0, 1.0) * 255.0).round() as u32;
    channel(color.r) | channel(color.g) << 8 | channel(color.b) << 16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_colors_convert_rgb_to_win32_colorref() {
        assert_eq!(colorref(gpui::rgb(0x123456)), 0x0056_3412);
        assert_eq!(colorref(gpui::rgb(0x000000)), 0);
        assert_eq!(colorref(gpui::rgb(0xffffff)), 0x00ff_ffff);
    }
}
