//! LeapSearch brand mark (magnifier with the leaping figure), derived from the
//! supplied artwork into clean transparent-orange assets shared by the in-app
//! About/onboarding/settings panes, the window/taskbar icon and the tray.

use std::sync::OnceLock;

use rune::{El, ImageLimits, Pixels, SurfaceFit, el};

/// 512 px transparent RGBA mark for the window/taskbar icon and in-app pixels.
pub(crate) const LOGO_PNG: &[u8] = include_bytes!("../assets/leapsearch-logo.png");
/// 256 px copy written into the user's hicolor icon theme by desktop integration.
pub(crate) const LOGO_256_PNG: &[u8] = include_bytes!("../assets/leapsearch-logo-256.png");
/// 64 px mark for tray/status-notifier hosts.
pub(crate) const TRAY_LOGO_PNG: &[u8] = include_bytes!("../assets/leapsearch-tray.png");

fn logo_pixels() -> &'static Pixels {
    static LOGO: OnceLock<Pixels> = OnceLock::new();
    LOGO.get_or_init(|| {
        let (width, height, rgba) =
            rune::raster_rgba_contain(LOGO_PNG, 512, 512, ImageLimits::new())
                .expect("embedded LeapSearch logo decodes");
        Pixels::from_rgba(width, height, rgba)
    })
}

/// The orange LeapSearch logo mark at `size` points, hidden from accessibility
/// trees because the neighbouring title names the app.
pub(crate) fn mark(key: &str, size: f32) -> El {
    el().key(key)
        .size(size, size)
        .pixels_fit(logo_pixels(), SurfaceFit::Fit)
        .a11y_hidden()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_logo_assets_are_transparent_orange_pngs() {
        for bytes in [LOGO_PNG, LOGO_256_PNG, TRAY_LOGO_PNG] {
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        }
        let (width, height, rgba) =
            rune::raster_rgba_contain(LOGO_PNG, 512, 512, ImageLimits::new())
                .expect("512 px mark decodes");
        assert_eq!((width, height), (512, 512));
        assert_eq!(rgba.len(), 512 * 512 * 4);
        for (x, y) in [(0, 0), (511, 0), (0, 511), (511, 511)] {
            let alpha = rgba[(y * 512 + x) * 4 + 3];
            assert_eq!(alpha, 0, "corner ({x}, {y}) must stay transparent");
        }
        let mut visible = 0usize;
        let mut orange = 0usize;
        for pixel in rgba.as_chunks::<4>().0 {
            if pixel[3] > 32 {
                visible += 1;
                if pixel[3] > 200 && pixel[0] > 180 && pixel[1] < 140 && pixel[2] < 80 {
                    orange += 1;
                }
            }
        }
        assert!(visible > 30_000, "mark should be visible: {visible} px");
        assert!(
            orange > 20_000,
            "mark should remain brand orange: {orange} px"
        );

        let (icon_w, icon_h, _) =
            rune::raster_rgba_contain(LOGO_256_PNG, 256, 256, ImageLimits::new())
                .expect("256 px icon decodes");
        assert_eq!((icon_w, icon_h), (256, 256));
        let (tray_w, tray_h, _) =
            rune::raster_rgba_contain(TRAY_LOGO_PNG, 64, 64, ImageLimits::new())
                .expect("tray mark decodes");
        assert_eq!((tray_w, tray_h), (64, 64));
        assert!(rune::TrayIcon::from_png(TRAY_LOGO_PNG).is_ok());
    }
}
