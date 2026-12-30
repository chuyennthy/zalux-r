//! Synchronize the native Windows caption without replacing window decorations.

use gpui::{App, AppContext, Decorations, Rgba, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_TEXT_COLOR,
        DWMWINDOWATTRIBUTE,
    },
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        WindowsAndMessaging::{
            GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_STYLE, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SystemParametersInfoW,
            SPI_GETHIGHCONTRAST,
        },
    },
};

pub(crate) fn sync(window: &Window, background: Rgba, foreground: Rgba, cx: &mut App) {
    if !matches!(window.window_decorations(), Decorations::Server) || window.is_fullscreen() {
        return;
    }
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = handle.hwnd.get() as HWND;
    // HIGH-02: `SetWindowLongPtrW` + `SetWindowPos(SWP_FRAMECHANGED)` gửi đồng
    // bộ `WM_SIZE` — không được gọi khi `AppCell` đang mượn. Chỉ khi style còn
    // thiếu `WS_CAPTION` mới hẹn một tác vụ foreground chạy SAU khi borrow hiện
    // tại nhả hết và cửa sổ vẫn còn ở chế độ cửa sổ thường.
    // SAFETY: HWND từ cửa sổ GPUI sống trên UI thread (cùng hợp đồng DWM bên dưới).
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
    if should_apply_caption_style(
        matches!(window.window_decorations(), Decorations::Server),
        window.is_fullscreen(),
        style,
    )
    .is_some()
    {
        let win_handle = window.window_handle();
        let hwnd_raw = hwnd as usize;
        cx.spawn(async move |cx: &mut gpui::AsyncApp| {
            let still_windowed = cx
                .update_window(win_handle, |_, window, _| {
                    matches!(window.window_decorations(), Decorations::Server)
                        && !window.is_fullscreen()
                })
                .unwrap_or(false);
            if still_windowed {
                ensure_native_caption_style(hwnd_raw as HWND);
            }
        })
        .detach();
    }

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

/// `WS_CAPTION` (`WS_BORDER | WS_DLGFRAME`) — một số bản Windows 10 LTSC thiếu
/// bit này khiến DWM không vẽ caption dù đã đặt `DWMWA_CAPTION_COLOR`.
const WS_CAPTION_BITS: isize = 0x00C0_0000;

/// Thêm `WS_CAPTION` nếu còn thiếu; trả `None` khi đã đủ (idempotent, không lặp `SetWindowPos`).
fn ensure_caption_style_bits(style: isize) -> Option<isize> {
    if style & WS_CAPTION_BITS == WS_CAPTION_BITS {
        None
    } else {
        Some(style | WS_CAPTION_BITS)
    }
}

/// Chốt thuần (HIGH-02): chỉ bù `WS_CAPTION` khi cửa sổ Server-decoration,
/// KHÔNG fullscreen (GPUI gỡ `WS_CAPTION` khi fullscreen — ghi đè lại sẽ phá
/// khung), style đọc được (≠ 0) và còn thiếu bit.
fn should_apply_caption_style(
    is_server_decorations: bool,
    is_fullscreen: bool,
    style: isize,
) -> Option<isize> {
    if !is_server_decorations || is_fullscreen || style == 0 {
        return None;
    }
    ensure_caption_style_bits(style)
}

fn ensure_native_caption_style(hwnd: HWND) {
    // SAFETY: HWND comes from the live GPUI window on its UI thread (same
    // contract as the DWM calls below); GWL_STYLE read/write are plain style queries.
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
    if style != 0 {
        if let Some(next) = ensure_caption_style_bits(style) {
            unsafe {
                SetWindowLongPtrW(hwnd, GWL_STYLE, next);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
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
    fn caption_style_guard_adds_missing_ws_caption_idempotently() {
        let missing = 0x1000_0000_isize; // e.g. WS_VISIBLE without WS_CAPTION
        let once = ensure_caption_style_bits(missing).expect("missing WS_CAPTION must be added");
        assert_eq!(once, missing | WS_CAPTION_BITS);
        assert_eq!(ensure_caption_style_bits(once), None);
        // Partial bits (only one half of WS_CAPTION) are completed, then idempotent.
        assert_eq!(ensure_caption_style_bits(0x0040_0000), Some(WS_CAPTION_BITS));
        assert_eq!(ensure_caption_style_bits(WS_CAPTION_BITS | 0x1000_0000), None);
    }

    #[test]
    fn should_apply_caption_style_guards_fullscreen_and_missing_bits() {
        let missing = 0x1000_0000_isize; // WS_VISIBLE, thiếu WS_CAPTION
        // Thiếu WS_CAPTION ở cửa sổ thường -> Some(style đã bù).
        assert_eq!(
            should_apply_caption_style(true, false, missing),
            Some(missing | WS_CAPTION_BITS)
        );
        // Đã đủ bit -> None (idempotent).
        assert_eq!(
            should_apply_caption_style(true, false, missing | WS_CAPTION_BITS),
            None
        );
        // Fullscreen: GPUI chủ động gỡ WS_CAPTION -> không bao giờ ghi đè lại.
        assert_eq!(should_apply_caption_style(true, true, missing), None);
        // Style 0 (đọc lỗi) và Client decorations -> None.
        assert_eq!(should_apply_caption_style(true, false, 0), None);
        assert_eq!(should_apply_caption_style(false, false, missing), None);
    }

    #[test]
    fn caption_colors_convert_rgb_to_win32_colorref() {
        assert_eq!(colorref(gpui::rgb(0x123456)), 0x0056_3412);
        assert_eq!(colorref(gpui::rgb(0x000000)), 0);
        assert_eq!(colorref(gpui::rgb(0xffffff)), 0x00ff_ffff);
    }
}
