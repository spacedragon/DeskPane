//! Display geometry in Core Graphics points.
//!
//! The protocol maps normalized coordinates onto `DisplayInfo` width and
//! height. Those values are points here, so the same numbers can be posted
//! with `CGEvent`. Pixel size is only the encode resolution.

use deskpane_protocol::DisplayInfo;

use super::ffi::{self, DpDisplay};

pub const MAX_LONG_EDGE: u32 = 1920;

pub fn capture_fps(max_fps: u32) -> u32 {
    if max_fps == 0 {
        60
    } else {
        max_fps.clamp(15, 60)
    }
}

pub fn encode_size(width_px: u32, height_px: u32, max_long_edge: u32) -> (u32, u32) {
    let (w, h) = (width_px.max(2), height_px.max(2));
    let long = w.max(h);
    let edge = max_long_edge.max(2);
    let (mut ow, mut oh) = if long <= edge {
        (w, h)
    } else {
        let scale = f64::from(edge) / f64::from(long);
        (
            (f64::from(w) * scale).round() as u32,
            (f64::from(h) * scale).round() as u32,
        )
    };
    ow = ow.max(2) & !1;
    oh = oh.max(2) & !1;
    (ow, oh)
}

pub fn wheel_lines(delta: i32) -> i32 {
    if delta == 0 {
        return 0;
    }
    let lines = delta / 120;
    if lines == 0 {
        delta.signum()
    } else {
        lines
    }
}

pub fn list_displays() -> Result<Vec<DisplayInfo>, String> {
    Ok(raw_displays()?.into_iter().map(display_info).collect())
}

pub fn find_display(id: &str) -> Result<DpDisplay, String> {
    let displays = raw_displays().map_err(|_| "display-unavailable".to_string())?;
    let display = if id.is_empty() {
        displays
            .iter()
            .copied()
            .find(|item| item.primary == 1)
            .or_else(|| displays.first().copied())
    } else {
        let wanted = id.parse::<u32>().map_err(|_| "display-unavailable".to_string())?;
        displays.into_iter().find(|item| item.id == wanted)
    };
    display.ok_or_else(|| "display-unavailable".into())
}

fn raw_displays() -> Result<Vec<DpDisplay>, String> {
    let mut raw = [DpDisplay::default(); 32];
    let mut count = 0u32;
    let rc = unsafe { ffi::dp_list_displays(raw.as_mut_ptr(), raw.len() as u32, &mut count) };
    if rc != 0 {
        return Err("could not list displays".into());
    }
    Ok(raw.into_iter().take(count as usize).collect())
}

fn display_info(display: DpDisplay) -> DisplayInfo {
    let dpi = if display.width_pt == 0 {
        1.0
    } else {
        f64::from(display.width_px) / f64::from(display.width_pt)
    };
    DisplayInfo {
        id: display.id.to_string(),
        name: "Display".into(),
        x: display.x,
        y: display.y,
        width: display.width_pt,
        height: display.height_pt,
        dpi_scale: dpi,
        is_primary: display.primary != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_protocol::map_normalized_to_virtual_desktop;

    #[test]
    fn encode_size_stays_even_and_within_the_long_edge() {
        assert_eq!(encode_size(1919, 100, MAX_LONG_EDGE), (1918, 100));
        assert_eq!(encode_size(3, 3, MAX_LONG_EDGE), (2, 2));
        assert_eq!(encode_size(3840, 2160, MAX_LONG_EDGE), (1920, 1080));
        assert_eq!(encode_size(1280, 800, MAX_LONG_EDGE), (1280, 800));
    }

    #[test]
    fn capture_rate_stays_inside_the_mac_range() {
        assert_eq!(capture_fps(0), 60);
        assert_eq!(capture_fps(10), 15);
        assert_eq!(capture_fps(30), 30);
        assert_eq!(capture_fps(480), 60);
    }

    #[test]
    fn wheel_notches_become_at_least_one_line() {
        assert_eq!(wheel_lines(120), 1);
        assert_eq!(wheel_lines(60), 1);
        assert_eq!(wheel_lines(-120), -1);
        assert_eq!(wheel_lines(0), 0);
        assert_eq!(wheel_lines(240), 2);
    }

    #[test]
    fn negative_display_origins_stay_in_points() {
        let display = DisplayInfo {
            id: "2".into(),
            name: "Display".into(),
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: 2.0,
            is_primary: false,
        };
        let point = map_normalized_to_virtual_desktop(
            0.0,
            1.0,
            &display,
            std::slice::from_ref(&display),
        )
        .unwrap();
        assert_eq!((point.desktop_x, point.desktop_y), (-1920, 1079));
    }

    #[test]
    fn core_graphics_lists_displays_without_capturing() {
        let displays = list_displays().unwrap();
        for display in &displays {
            assert!(display.width > 0 && display.height > 0);
            assert!(display.dpi_scale > 0.0);
            assert_eq!(display.name, "Display");
        }
        eprintln!("display count {}", displays.len());
    }
}
