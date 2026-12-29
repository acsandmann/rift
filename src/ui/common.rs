use objc2_core_foundation::{CGPoint, CGRect, CGSize};

#[derive(Clone, Copy, Debug)]
pub(super) struct WindowLayoutMetrics {
    scale: f64,
    x_offset: f64,
    y_offset: f64,
    min_x: f64,
    min_y: f64,
    disp_h: f64,
}

impl WindowLayoutMetrics {
    pub(super) fn rect_for(&self, window: &CGRect, min_size: f64, gap: f64) -> CGRect {
        let wx = window.origin.x - self.min_x;
        let wy_top = window.origin.y - self.min_y + window.size.height;
        let wy = self.disp_h - wy_top;
        let ww = window.size.width;
        let wh = window.size.height;

        let mut rx = self.x_offset + wx * self.scale;
        let mut ry = self.y_offset + wy * self.scale;
        let mut rw = (ww * self.scale).max(min_size);
        let mut rh = (wh * self.scale).max(min_size);

        if rw > (min_size + gap) {
            rx += gap / 2.0;
            rw -= gap;
        }
        if rh > (min_size + gap) {
            ry += gap / 2.0;
            rh -= gap;
        }

        CGRect::new(CGPoint::new(rx, ry), CGSize::new(rw, rh))
    }
}

pub(super) fn compute_window_layout_metrics(
    windows: &[CGRect],
    bounds: CGRect,
    inset: f64,
) -> WindowLayoutMetrics {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    for w in windows {
        min_x = min_x.min(w.origin.x);
        min_y = min_y.min(w.origin.y);
        max_x = max_x.max(w.origin.x + w.size.width);
        max_y = max_y.max(w.origin.y + w.size.height);
    }

    let disp_w = (max_x - min_x).max(1.0);
    let disp_h = (max_y - min_y).max(1.0);

    let cx = bounds.origin.x + inset;
    let cy = bounds.origin.y + inset;
    let cw = (bounds.size.width - 2.0 * inset).max(1.0);
    let ch = (bounds.size.height - 2.0 * inset).max(1.0);

    let scale = (cw / disp_w).min(ch / disp_h);
    let x_offset = cx + (cw - disp_w * scale) / 2.0;
    let y_offset = cy + (ch - disp_h * scale) / 2.0;

    WindowLayoutMetrics {
        scale,
        x_offset,
        y_offset,
        min_x,
        min_y,
        disp_h,
    }
}
