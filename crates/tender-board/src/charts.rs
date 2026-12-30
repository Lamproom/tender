//! Cairo charts for Tender's Tier 5 Spend & Renewal Ledger window.
//! Every color resolves live through `bar_anchor::look::Ink::of` so all 8 Lamproom palettes match.

use bar_anchor::look::Ink;
use bar_anchor::widgets::{self, Status, label, set_status};
use gtk::prelude::*;
use tender_core::spend::{CategoryBurn, MonthForecast};

fn rounded_rect(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let pi = std::f64::consts::PI;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -pi / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, pi / 2.0);
    cr.arc(x + r, y + h - r, r, pi / 2.0, pi);
    cr.arc(x + r, y + r, r, pi, 3.0 * pi / 2.0);
    cr.close_path();
}

fn category_color(ink: &Ink, idx: usize) -> (f64, f64, f64) {
    match idx % 6 {
        0 => ink.frost,
        1 => ink.burn,
        2 => ink.violet,
        3 => ink.go,
        4 => ink.caution,
        _ => ink.accent,
    }
}

/// Ranked horizontal bar breakdown of monthly spend by category.
pub fn category_bars(items: Vec<CategoryBurn>) -> gtk::DrawingArea {
    let rows = items.len().max(1);
    let height = (rows as i32 * 30 + 18).clamp(80, 260);
    let area = gtk::DrawingArea::new();
    area.set_content_height(height);
    area.set_hexpand(true);
    area.set_vexpand(false);

    area.set_draw_func(move |w, cr, width, h| {
        let ink = Ink::of(w);
        let (wf, hf) = (width as f64, h as f64);
        if items.is_empty() {
            cr.set_source_rgb(ink.dim.0, ink.dim.1, ink.dim.2);
            cr.set_font_size(12.0);
            cr.move_to(12.0, hf / 2.0 + 4.0);
            let _ = cr.show_text("No recurring spend configured yet.");
            return;
        }
        let max_val = items
            .iter()
            .map(|c| c.monthly_usd)
            .fold(0.0_f64, f64::max)
            .max(1.0);
        let left_pad = 92.0;
        let right_pad = 112.0;
        let bar_max_w = (wf - left_pad - right_pad).max(40.0);
        let step = ((hf - 12.0) / items.len() as f64).max(24.0);

        cr.select_font_face(
            "monospace",
            gtk::cairo::FontSlant::Normal,
            gtk::cairo::FontWeight::Normal,
        );
        cr.set_font_size(11.5);

        for (i, item) in items.iter().enumerate() {
            let cy = 10.0 + i as f64 * step + step / 2.0;
            let bar_h = (step * 0.48).clamp(8.0, 14.0);
            let by = cy - bar_h / 2.0;

            // Category label
            cr.set_source_rgb(ink.fg.0, ink.fg.1, ink.fg.2);
            let cat: String = item.category.chars().take(10).collect();
            cr.move_to(4.0, cy + 4.0);
            let _ = cr.show_text(&cat);

            // Track
            rounded_rect(cr, left_pad, by, bar_max_w, bar_h, bar_h / 2.0);
            cr.set_source_rgb(ink.track.0, ink.track.1, ink.track.2);
            let _ = cr.fill();

            // Fill
            let frac = (item.monthly_usd / max_val).clamp(0.0, 1.0);
            let fill_w = (bar_max_w * frac).max(if item.monthly_usd > 0.0 { 4.0 } else { 0.0 });
            if fill_w > 0.0 {
                let col = category_color(&ink, i);
                rounded_rect(cr, left_pad, by, fill_w, bar_h, bar_h / 2.0);
                cr.set_source_rgb(col.0, col.1, col.2);
                let _ = cr.fill();
            }

            // Right readout ($/mo + %)
            cr.set_source_rgb(ink.bright.0, ink.bright.1, ink.bright.2);
            let val = format!("${:.0} ({:.0}%)", item.monthly_usd, item.share_pct);
            cr.move_to(left_pad + bar_max_w + 10.0, cy + 4.0);
            let _ = cr.show_text(&val);
        }
    });
    area
}

/// 12-month vertical stacked bar chart showing base monthly burn plus renewal spikes.
pub fn forecast_bars(months: Vec<MonthForecast>, monthly_cap: Option<f64>) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::new();
    area.set_content_height(190);
    area.set_hexpand(true);
    area.set_vexpand(false);

    area.set_draw_func(move |w, cr, width, h| {
        let ink = Ink::of(w);
        let (wf, hf) = (width as f64, h as f64);
        if months.is_empty() {
            return;
        }
        let top_pad = 22.0;
        let bottom_pad = 26.0;
        let left_pad = 44.0;
        let right_pad = 10.0;
        let plot_w = (wf - left_pad - right_pad).max(60.0);
        let plot_h = (hf - top_pad - bottom_pad).max(40.0);

        let data_max = months.iter().map(|m| m.total_usd).fold(0.0_f64, f64::max);
        let peak = monthly_cap.unwrap_or(0.0).max(data_max).max(10.0) * 1.12;

        cr.select_font_face(
            "monospace",
            gtk::cairo::FontSlant::Normal,
            gtk::cairo::FontWeight::Normal,
        );
        cr.set_font_size(10.5);

        // Baseline and horizontal mid gridline.
        cr.set_source_rgba(ink.border.0, ink.border.1, ink.border.2, 0.55);
        cr.set_line_width(1.0);
        let base_y = top_pad + plot_h;
        cr.move_to(left_pad, base_y);
        cr.line_to(left_pad + plot_w, base_y);
        let _ = cr.stroke();

        let mid_y = top_pad + plot_h * 0.5;
        cr.set_source_rgba(ink.border.0, ink.border.1, ink.border.2, 0.30);
        cr.move_to(left_pad, mid_y);
        cr.line_to(left_pad + plot_w, mid_y);
        let _ = cr.stroke();

        // Y-axis max and mid labels.
        cr.set_source_rgb(ink.dim.0, ink.dim.1, ink.dim.2);
        cr.move_to(2.0, top_pad + 4.0);
        let _ = cr.show_text(&format!("${:.0}", peak));
        cr.move_to(2.0, mid_y + 4.0);
        let _ = cr.show_text(&format!("${:.0}", peak * 0.5));
        cr.move_to(2.0, base_y + 4.0);
        let _ = cr.show_text("$0");

        let slot_w = plot_w / months.len() as f64;
        let bar_w = (slot_w * 0.62).clamp(8.0, 32.0);
        for (i, m) in months.iter().enumerate() {
            let cx = left_pad + i as f64 * slot_w + slot_w / 2.0;
            let bx = cx - bar_w / 2.0;
            let base_h = (m.base_monthly_usd / peak * plot_h).clamp(0.0, plot_h);
            let ren_h = (m.renewals_usd / peak * plot_h).clamp(0.0, plot_h - base_h);

            if base_h > 0.5 {
                rounded_rect(cr, bx, base_y - base_h, bar_w, base_h, 3.0);
                cr.set_source_rgb(ink.frost.0, ink.frost.1, ink.frost.2);
                let _ = cr.fill();
            }
            if ren_h > 0.5 {
                rounded_rect(cr, bx, base_y - base_h - ren_h, bar_w, ren_h, 3.0);
                let col = if m.renewals_usd > m.base_monthly_usd.max(1.0) {
                    ink.burn
                } else {
                    ink.caution
                };
                cr.set_source_rgb(col.0, col.1, col.2);
                let _ = cr.fill();
            }
            if m.renewals_usd > 0.0 {
                cr.set_source_rgb(ink.bright.0, ink.bright.1, ink.bright.2);
                let txt = format!("${:.0}", m.total_usd);
                let tx = (cx - (txt.len() as f64 * 3.0)).max(left_pad);
                cr.move_to(tx, (base_y - base_h - ren_h - 5.0).max(11.0));
                let _ = cr.show_text(&txt);
            }

            cr.set_source_rgb(ink.dim.0, ink.dim.1, ink.dim.2);
            let lx = cx - (m.label.len() as f64 * 3.1);
            cr.move_to(lx, base_y + 15.0);
            let _ = cr.show_text(&m.label);
        }

        // Optional monthly budget cap line.
        if let Some(cap) = monthly_cap
            && cap > 0.0
        {
            let cy = base_y - (cap / peak * plot_h).clamp(0.0, plot_h);
            cr.set_source_rgb(ink.stop.0, ink.stop.1, ink.stop.2);
            cr.set_line_width(1.25);
            cr.set_dash(&[5.0, 4.0], 0.0);
            cr.move_to(left_pad, cy);
            cr.line_to(left_pad + plot_w, cy);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
        }
    });
    area
}

/// Budget cap bar rendered with shared `bar_anchor::widgets::meter`.
pub fn cap_meter(spent: f64, cap: f64) -> gtk::Box {
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 5);
    let frac = if cap > 0.0 {
        (spent / cap).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let status = if spent > cap {
        Status::Stop
    } else if frac >= 0.85 {
        Status::Caution
    } else {
        Status::Frost
    };
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let title = label("MONTHLY BUDGET CAP", &["k-micro", "dim"]);
    title.set_hexpand(true);
    let right_cls = match status {
        Status::Stop => "stop",
        Status::Caution => "caution",
        _ => "frost",
    };
    let val = label(
        &format!(
            "${spent:.2} / ${cap:.2} ({:.0}%)",
            spent / cap.max(1.0) * 100.0
        ),
        &["k-meta", "num", right_cls],
    );
    top.append(&title);
    top.append(&val);
    wrap.append(&top);

    let bar = widgets::meter(frac, false);
    set_status(&bar, status);
    wrap.append(&bar);
    wrap
}
