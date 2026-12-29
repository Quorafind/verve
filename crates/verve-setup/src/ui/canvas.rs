//! Vector UI renderer (`tiny-skia`) + crisp native text command builder.
//!
//! All geometry, rounded surfaces, icons, progress tracks, and Verve's original SMIL SVG
//! animations are rasterized via `tiny-skia`; text commands are composited with ClearType GDI
//! directly onto the same 32-bit BGRA DIB buffer before a single zero-flicker `BitBlt`.

use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Stroke,
    Transform,
};

use crate::anim::{BrandAnimator, BrandMotion};
use crate::cli::Edition;
use crate::install::Stage;
use crate::theme::{Palette, Strings};
use crate::ui::layout::{ControlId, Model, Rect, Screen, TITLEBAR_HEIGHT, WINDOW_WIDTH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontKind {
    Ui,
    Mono,
}

#[derive(Clone, Debug)]
pub struct TextDraw {
    pub rect: Rect,
    pub text: String,
    pub size_pt: f32,
    pub weight: i32,
    pub color: u32,
    pub align: TextAlign,
    pub font: FontKind,
    pub multiline: bool,
}

pub struct FrameOutput {
    pub pixmap: Pixmap,
    pub texts: Vec<TextDraw>,
}

fn color_rgb(rgb: u32, alpha: u8) -> Color {
    let r = ((rgb >> 16) & 0xFF) as u8;
    let g = ((rgb >> 8) & 0xFF) as u8;
    let b = (rgb & 0xFF) as u8;
    Color::from_rgba8(r, g, b, alpha)
}

fn rounded_rect_path(r: Rect, radius: f32) -> Option<Path> {
    if r.w <= 0.0 || r.h <= 0.0 {
        return None;
    }
    let rad = radius.min(r.w * 0.5).min(r.h * 0.5).max(0.0);
    let x0 = r.x;
    let y0 = r.y;
    let x1 = r.x + r.w;
    let y1 = r.y + r.h;
    let mut pb = PathBuilder::new();
    if rad <= 0.01 {
        pb.move_to(x0, y0);
        pb.line_to(x1, y0);
        pb.line_to(x1, y1);
        pb.line_to(x0, y1);
        pb.close();
        return pb.finish();
    }
    // Kappa for circular cubic bezier approximation
    let k = rad * 0.552_284_8;
    pb.move_to(x0 + rad, y0);
    pb.line_to(x1 - rad, y0);
    pb.cubic_to(x1 - rad + k, y0, x1, y0 + rad - k, x1, y0 + rad);
    pb.line_to(x1, y1 - rad);
    pb.cubic_to(x1, y1 - rad + k, x1 - rad + k, y1, x1 - rad, y1);
    pb.line_to(x0 + rad, y1);
    pb.cubic_to(x0 + rad - k, y1, x0, y1 - rad + k, x0, y1 - rad);
    pb.line_to(x0, y0 + rad);
    pb.cubic_to(x0, y0 + rad - k, x0 + rad - k, y0, x0 + rad, y0);
    pb.close();
    pb.finish()
}

fn fill_round_rect(pm: &mut Pixmap, scale: f32, r: Rect, radius: f32, rgb: u32, alpha: u8) {
    let Some(path) = rounded_rect_path(r, radius) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color_rgb(rgb, alpha));
    paint.anti_alias = true;
    pm.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::from_scale(scale, scale),
        None,
    );
}

fn stroke_round_rect(
    pm: &mut Pixmap,
    scale: f32,
    r: Rect,
    radius: f32,
    width: f32,
    rgb: u32,
    alpha: u8,
) {
    let inset = width * 0.5;
    let shrunk = Rect::new(r.x + inset, r.y + inset, r.w - width, r.h - width);
    let Some(path) = rounded_rect_path(shrunk, (radius - inset).max(0.0)) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color_rgb(rgb, alpha));
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pm.stroke_path(
        &path,
        &paint,
        &stroke,
        Transform::from_scale(scale, scale),
        None,
    );
}

fn draw_line(pm: &mut Pixmap, scale: f32, p0: (f32, f32), p1: (f32, f32), width: f32, rgb: u32) {
    let mut pb = PathBuilder::new();
    pb.move_to(p0.0, p0.1);
    pb.line_to(p1.0, p1.1);
    let Some(path) = pb.finish() else { return };
    let mut paint = Paint::default();
    paint.set_color(color_rgb(rgb, 255));
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        ..Stroke::default()
    };
    pm.stroke_path(
        &path,
        &paint,
        &stroke,
        Transform::from_scale(scale, scale),
        None,
    );
}

fn draw_check_icon(pm: &mut Pixmap, scale: f32, cx: f32, cy: f32, size: f32, width: f32, rgb: u32) {
    let mut pb = PathBuilder::new();
    pb.move_to(cx - size * 0.36, cy + size * 0.02);
    pb.line_to(cx - size * 0.08, cy + size * 0.30);
    pb.line_to(cx + size * 0.38, cy - size * 0.26);
    let Some(path) = pb.finish() else { return };
    let mut paint = Paint::default();
    paint.set_color(color_rgb(rgb, 255));
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pm.stroke_path(
        &path,
        &paint,
        &stroke,
        Transform::from_scale(scale, scale),
        None,
    );
}

struct ButtonSpec<'a> {
    rect: Rect,
    label: &'a str,
    primary: bool,
    cid: ControlId,
}

fn draw_button(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    scale: f32,
    p: Palette,
    btn: ButtonSpec<'_>,
) {
    let hovered = model.hovered == Some(btn.cid);
    let pressed = model.pressed == Some(btn.cid);
    let (bg, border, fg) = if btn.primary {
        let bg = if pressed {
            p.primary_pressed
        } else if hovered {
            p.primary_hover
        } else {
            p.primary_bg
        };
        (bg, None, p.primary_fg)
    } else {
        let bg = if pressed {
            p.surface_hover
        } else if hovered {
            p.surface_subtle
        } else {
            p.surface
        };
        (bg, Some(p.rule_strong), p.ink)
    };
    fill_round_rect(pm, scale, btn.rect, 10.0, bg, 255);
    if let Some(bc) = border {
        stroke_round_rect(pm, scale, btn.rect, 10.0, 1.0, bc, 255);
    }
    texts.push(TextDraw {
        rect: btn.rect,
        text: btn.label.to_owned(),
        size_pt: if btn.primary { 14.0 } else { 13.0 },
        weight: if btn.primary { 600 } else { 500 },
        color: fg,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });
}

struct CheckboxSpec<'a> {
    rect: Rect,
    checked: bool,
    cid: ControlId,
    label: &'a str,
}

fn draw_checkbox(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    scale: f32,
    p: Palette,
    cb: CheckboxSpec<'_>,
) {
    let hovered = model.hovered == Some(cb.cid);
    let box_rect = Rect::new(cb.rect.x, cb.rect.y + (cb.rect.h - 16.0) * 0.5, 16.0, 16.0);
    if cb.checked {
        fill_round_rect(pm, scale, box_rect, 4.5, p.primary_bg, 255);
        draw_check_icon(
            pm,
            scale,
            box_rect.x + 8.0,
            box_rect.y + 8.0,
            10.5,
            1.8,
            p.primary_fg,
        );
    } else {
        fill_round_rect(
            pm,
            scale,
            box_rect,
            4.5,
            if hovered { p.surface_subtle } else { p.surface },
            255,
        );
        stroke_round_rect(
            pm,
            scale,
            box_rect,
            4.5,
            1.2,
            if hovered { p.ink_muted } else { p.rule_strong },
            255,
        );
    }
    texts.push(TextDraw {
        rect: Rect::new(cb.rect.x + 25.0, cb.rect.y, cb.rect.w - 25.0, cb.rect.h),
        text: cb.label.to_owned(),
        size_pt: 12.5,
        weight: 400,
        color: p.ink_secondary,
        align: TextAlign::Left,
        font: FontKind::Ui,
        multiline: false,
    });
}

/// Renders one complete frame of Verve Setup at logical dimensions `(WINDOW_WIDTH, model.logical_height())`
/// scaled by `scale`.
pub fn render_frame(
    model: &Model,
    animator: &mut BrandAnimator,
    p: Palette,
    s: Strings,
    scale: f32,
) -> Option<FrameOutput> {
    let logical_w = WINDOW_WIDTH;
    let logical_h = model.logical_height();
    let px_w = (logical_w * scale).round().max(1.0) as u32;
    let px_h = (logical_h * scale).round().max(1.0) as u32;
    let mut pm = Pixmap::new(px_w, px_h)?;
    pm.fill(color_rgb(p.paper, 255));
    let mut texts = Vec::with_capacity(24);

    // Subtle outer hairline border so the frameless window reads crisply on any wallpaper.
    stroke_round_rect(
        &mut pm,
        scale,
        Rect::new(0.0, 0.0, logical_w, logical_h),
        0.0,
        1.0,
        p.rule,
        255,
    );

    draw_titlebar(&mut pm, &mut texts, model, p, scale);
    draw_brand_stage(&mut pm, model, animator, p, scale);

    match &model.screen {
        Screen::Ready => draw_ready(&mut pm, &mut texts, model, p, s, scale),
        Screen::Installing {
            stage,
            fraction,
            detail,
        } => draw_installing(
            &mut pm, &mut texts, model, *stage, *fraction, detail, p, s, scale,
        ),
        Screen::Done {
            version,
            edition,
            registered_default_browser,
            ..
        } => draw_done(
            &mut pm,
            &mut texts,
            model,
            version,
            *edition,
            *registered_default_browser,
            p,
            s,
            scale,
        ),
        Screen::Failed { message } => draw_failed(&mut pm, &mut texts, model, message, p, s, scale),
        Screen::UninstallConfirm => draw_uninstall_confirm(&mut pm, &mut texts, model, p, s, scale),
        Screen::Uninstalling { fraction, detail } => draw_installing(
            &mut pm,
            &mut texts,
            model,
            Stage::Uninstalling,
            *fraction,
            detail,
            p,
            s,
            scale,
        ),
        Screen::UninstallDone { .. } => {
            draw_uninstall_done(&mut pm, &mut texts, model, p, s, scale)
        }
    }

    // Minimal footer note
    texts.push(TextDraw {
        rect: Rect::new(24.0, logical_h - 32.0, logical_w - 48.0, 20.0),
        text: s.footer_note.to_owned(),
        size_pt: 11.0,
        weight: 400,
        color: p.ink_muted,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    Some(FrameOutput { pixmap: pm, texts })
}

fn draw_titlebar(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    p: Palette,
    scale: f32,
) {
    // Minimal wordmark on top-left
    texts.push(TextDraw {
        rect: Rect::new(18.0, 12.0, 180.0, TITLEBAR_HEIGHT - 20.0),
        text: "VERVE SETUP".to_owned(),
        size_pt: 10.5,
        weight: 600,
        color: p.ink_muted,
        align: TextAlign::Left,
        font: FontKind::Mono,
        multiline: false,
    });

    let min_rect = Rect::new(WINDOW_WIDTH - 76.0, 10.0, 30.0, 28.0);
    if model.hovered == Some(ControlId::Minimize) {
        fill_round_rect(pm, scale, min_rect, 7.0, p.surface_hover, 255);
    }
    draw_line(
        pm,
        scale,
        (min_rect.x + 10.0, min_rect.y + 14.5),
        (min_rect.x + 20.0, min_rect.y + 14.5),
        1.3,
        p.ink_secondary,
    );

    let close_rect = Rect::new(WINDOW_WIDTH - 42.0, 10.0, 30.0, 28.0);
    let close_hover = model.hovered == Some(ControlId::Close);
    if close_hover {
        fill_round_rect(pm, scale, close_rect, 7.0, p.danger, 255);
    }
    let x_color = if close_hover {
        0xFFFFFF
    } else {
        p.ink_secondary
    };
    draw_line(
        pm,
        scale,
        (close_rect.x + 10.5, close_rect.y + 9.5),
        (close_rect.x + 19.5, close_rect.y + 18.5),
        1.4,
        x_color,
    );
    draw_line(
        pm,
        scale,
        (close_rect.x + 19.5, close_rect.y + 9.5),
        (close_rect.x + 10.5, close_rect.y + 18.5),
        1.4,
        x_color,
    );
}

fn draw_status_badge(pm: &mut Pixmap, screen: &Screen, cx: f32, cy: f32, p: Palette, scale: f32) {
    match screen {
        Screen::Done { .. } | Screen::UninstallDone { .. } => {
            fill_round_rect(
                pm,
                scale,
                Rect::new(cx - 14.0, cy - 14.0, 28.0, 28.0),
                14.0,
                p.paper,
                255,
            );
            fill_round_rect(
                pm,
                scale,
                Rect::new(cx - 11.5, cy - 11.5, 23.0, 23.0),
                11.5,
                p.positive,
                255,
            );
            draw_check_icon(pm, scale, cx, cy, 12.0, 2.2, 0xFFFFFF);
        }
        Screen::Failed { .. } => {
            fill_round_rect(
                pm,
                scale,
                Rect::new(cx - 14.0, cy - 14.0, 28.0, 28.0),
                14.0,
                p.paper,
                255,
            );
            fill_round_rect(
                pm,
                scale,
                Rect::new(cx - 11.5, cy - 11.5, 23.0, 23.0),
                11.5,
                p.danger,
                255,
            );
            draw_line(pm, scale, (cx, cy - 5.0), (cx, cy + 1.5), 2.2, 0xFFFFFF);
            fill_round_rect(
                pm,
                scale,
                Rect::new(cx - 1.3, cy + 4.0, 2.6, 2.6),
                1.3,
                0xFFFFFF,
                255,
            );
        }
        _ => {}
    }
}

fn draw_brand_stage(
    pm: &mut Pixmap,
    model: &Model,
    animator: &mut BrandAnimator,
    p: Palette,
    scale: f32,
) {
    let side_logical = 96.0_f32;
    let side_px = (side_logical * scale).round().max(16.0) as u32;
    animator.set_size(side_px);

    let motion = if model.reduce_motion {
        BrandMotion::Static
    } else if matches!(
        model.screen,
        Screen::Installing { .. } | Screen::Uninstalling { .. }
    ) {
        BrandMotion::Loading(BrandAnimator::loading_step(model.work_elapsed))
    } else if let Some(step) = BrandAnimator::intro_step(model.intro_elapsed) {
        BrandMotion::Intro(step)
    } else {
        BrandMotion::Static
    };

    let x_px = (((WINDOW_WIDTH - side_logical) * 0.5) * scale).round() as i32;
    let y_px = (72.0 * scale).round() as i32;
    if let Some(mark) = animator.frame(motion) {
        pm.draw_pixmap(
            x_px,
            y_px,
            mark.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }

    let badge_cx = (WINDOW_WIDTH + side_logical) * 0.5 - 6.0;
    let badge_cy = 72.0 + side_logical - 6.0;
    draw_status_badge(pm, &model.screen, badge_cx, badge_cy, p, scale);
}

fn estimate_text_width(s: &str, ascii_px: f32, cjk_px: f32) -> f32 {
    s.chars()
        .map(|c| if c.is_ascii() { ascii_px } else { cjk_px })
        .sum()
}

fn draw_pill(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    scale: f32,
    center_x: f32,
    y: f32,
    label: &str,
    p: Palette,
) {
    let est_w = (estimate_text_width(label, 7.0, 12.6) + 28.0).clamp(112.0, 368.0);
    let rect = Rect::new(center_x - est_w * 0.5, y, est_w, 24.0);
    fill_round_rect(pm, scale, rect, 12.0, p.badge_bg, 255);
    stroke_round_rect(pm, scale, rect, 12.0, 1.0, p.rule, 255);
    texts.push(TextDraw {
        rect,
        text: label.to_owned(),
        size_pt: 11.5,
        weight: 500,
        color: p.ink_secondary,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });
}

fn draw_ready(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    p: Palette,
    s: Strings,
    scale: f32,
) {
    let w = WINDOW_WIDTH;
    let pad = 36.0;
    let content_w = w - pad * 2.0;

    texts.push(TextDraw {
        rect: Rect::new(pad, 186.0, content_w, 34.0),
        text: "Verve Browser".to_owned(),
        size_pt: 25.0,
        weight: 600,
        color: p.ink,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    let subtitle = if model.existing.is_some() {
        s.subtitle_upgrade
    } else {
        s.subtitle_install
    };
    texts.push(TextDraw {
        rect: Rect::new(pad, 224.0, content_w, 24.0),
        text: subtitle.to_owned(),
        size_pt: 13.0,
        weight: 400,
        color: p.ink_muted,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    let mode_tag = if model.is_offline() {
        s.badge_offline
    } else {
        s.badge_online
    };
    let badge_text = match (&model.existing, model.display_version()) {
        (Some(old), Some(new_v)) => format!("v{} → {new_v} · {mode_tag}", old.version),
        (Some(old), None) => format!("v{} → latest · {mode_tag}", old.version),
        (None, Some(new_v)) => format!("{new_v} · {mode_tag}"),
        (None, None) => format!("{} · {mode_tag}", model.edition.id().to_uppercase()),
    };
    draw_pill(pm, texts, scale, w * 0.5, 260.0, &badge_text, p);

    let btn_label = if model.existing.is_some() {
        s.btn_upgrade
    } else {
        s.btn_install
    };
    draw_button(
        pm,
        texts,
        model,
        scale,
        p,
        ButtonSpec {
            rect: Rect::new(pad, 314.0, content_w, 46.0),
            label: btn_label,
            primary: true,
            cid: ControlId::PrimaryAction,
        },
    );

    let toggle_rect = Rect::new((w - 172.0) * 0.5, 376.0, 172.0, 30.0);
    if model.hovered == Some(ControlId::ToggleOptions) {
        fill_round_rect(pm, scale, toggle_rect, 8.0, p.surface_subtle, 255);
    }
    texts.push(TextDraw {
        rect: toggle_rect,
        text: if model.options_expanded {
            s.options_collapse
        } else {
            s.options_expand
        }
        .to_owned(),
        size_pt: 12.5,
        weight: 500,
        color: p.ink_secondary,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    if model.options_expanded {
        draw_options_card(pm, texts, model, p, s, scale);
    }
}

fn draw_edition_selector(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    row: Rect,
    p: Palette,
    s: Strings,
    scale: f32,
) {
    texts.push(TextDraw {
        rect: Rect::new(row.x, row.y, row.w, 18.0),
        text: s.label_edition.to_owned(),
        size_pt: 11.5,
        weight: 600,
        color: p.ink_muted,
        align: TextAlign::Left,
        font: FontKind::Ui,
        multiline: false,
    });
    let half = (row.w - 8.0) * 0.5;
    for (edition, cid, label, x) in [
        (Edition::Gpui, ControlId::EditionGpui, s.edition_gpui, row.x),
        (
            Edition::Rune,
            ControlId::EditionRune,
            s.edition_rune,
            row.x + half + 8.0,
        ),
    ] {
        let r = Rect::new(x, row.y + 22.0, half, 32.0);
        let selected = model.edition == edition;
        let hovered = model.hovered == Some(cid);
        let bg = if selected {
            p.primary_bg
        } else if hovered {
            p.surface_hover
        } else {
            p.surface_subtle
        };
        let fg = if selected {
            p.primary_fg
        } else {
            p.ink_secondary
        };
        fill_round_rect(pm, scale, r, 8.0, bg, 255);
        if !selected {
            stroke_round_rect(pm, scale, r, 8.0, 1.0, p.rule, 255);
        }
        texts.push(TextDraw {
            rect: r,
            text: label.to_owned(),
            size_pt: 12.0,
            weight: if selected { 600 } else { 500 },
            color: fg,
            align: TextAlign::Center,
            font: FontKind::Ui,
            multiline: false,
        });
    }
}

fn draw_location_row(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    row: Rect,
    p: Palette,
    s: Strings,
    scale: f32,
) {
    texts.push(TextDraw {
        rect: Rect::new(row.x, row.y, row.w, 18.0),
        text: s.label_location.to_owned(),
        size_pt: 11.5,
        weight: 600,
        color: p.ink_muted,
        align: TextAlign::Left,
        font: FontKind::Ui,
        multiline: false,
    });
    let path_box = Rect::new(row.x, row.y + 20.0, row.w - 72.0, 30.0);
    fill_round_rect(pm, scale, path_box, 7.0, p.surface_subtle, 255);
    stroke_round_rect(pm, scale, path_box, 7.0, 1.0, p.rule, 255);
    let path_display = ellipsize_middle(&model.install_dir.to_string_lossy(), 36);
    texts.push(TextDraw {
        rect: Rect::new(path_box.x + 9.0, path_box.y, path_box.w - 18.0, path_box.h),
        text: path_display,
        size_pt: 11.5,
        weight: 400,
        color: p.ink_secondary,
        align: TextAlign::Left,
        font: FontKind::Mono,
        multiline: false,
    });
    draw_button(
        pm,
        texts,
        model,
        scale,
        p,
        ButtonSpec {
            rect: Rect::new(row.x + row.w - 64.0, row.y + 20.0, 64.0, 30.0),
            label: s.btn_browse,
            primary: false,
            cid: ControlId::BrowseDir,
        },
    );
}

fn draw_options_card(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    p: Palette,
    s: Strings,
    scale: f32,
) {
    let pad = 36.0;
    let card_w = WINDOW_WIDTH - pad * 2.0;
    let card = Rect::new(pad, 414.0, card_w, 224.0);
    fill_round_rect(pm, scale, card, 12.0, p.surface, 255);
    stroke_round_rect(pm, scale, card, 12.0, 1.0, p.rule, 255);

    let ix = card.x + 16.0;
    let iw = card.w - 32.0;
    draw_edition_selector(
        pm,
        texts,
        model,
        Rect::new(ix, card.y + 12.0, iw, 54.0),
        p,
        s,
        scale,
    );
    draw_location_row(
        pm,
        texts,
        model,
        Rect::new(ix, card.y + 72.0, iw, 50.0),
        p,
        s,
        scale,
    );

    draw_checkbox(
        pm,
        texts,
        model,
        scale,
        p,
        CheckboxSpec {
            rect: Rect::new(ix, card.y + 134.0, iw, 26.0),
            checked: model.desktop_shortcut,
            cid: ControlId::CheckDesktop,
            label: s.opt_desktop_shortcut,
        },
    );
    draw_checkbox(
        pm,
        texts,
        model,
        scale,
        p,
        CheckboxSpec {
            rect: Rect::new(ix, card.y + 164.0, iw, 26.0),
            checked: model.register_default_browser,
            cid: ControlId::CheckDefaultBrowser,
            label: s.opt_default_browser,
        },
    );
    draw_checkbox(
        pm,
        texts,
        model,
        scale,
        p,
        CheckboxSpec {
            rect: Rect::new(ix, card.y + 194.0, iw, 26.0),
            checked: model.launch_after,
            cid: ControlId::CheckLaunchAfter,
            label: s.opt_launch_after,
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_installing(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    stage: Stage,
    fraction: f32,
    detail: &str,
    p: Palette,
    s: Strings,
    scale: f32,
) {
    let w = WINDOW_WIDTH;
    let pad = 36.0;
    let content_w = w - pad * 2.0;

    texts.push(TextDraw {
        rect: Rect::new(pad, 192.0, content_w, 32.0),
        text: "Verve Browser".to_owned(),
        size_pt: 23.0,
        weight: 600,
        color: p.ink,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    let stage_text = match stage {
        Stage::Resolving => s.stage_resolving,
        Stage::Downloading => s.stage_downloading,
        Stage::Verifying => s.stage_verifying,
        Stage::Extracting => s.stage_extracting,
        Stage::Registering => s.stage_registering,
        Stage::Uninstalling => s.stage_uninstalling,
    };
    texts.push(TextDraw {
        rect: Rect::new(pad, 232.0, content_w, 24.0),
        text: stage_text.to_owned(),
        size_pt: 13.5,
        weight: 500,
        color: p.ink_secondary,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    // Crisp minimal progress bar with Verve accent
    let track = Rect::new(pad, 286.0, content_w, 7.0);
    fill_round_rect(pm, scale, track, 3.5, p.track_bg, 255);
    let fill_w = (content_w * fraction.clamp(0.03, 1.0)).max(12.0);
    fill_round_rect(
        pm,
        scale,
        Rect::new(track.x, track.y, fill_w, track.h),
        3.5,
        p.primary_bg,
        255,
    );

    // Percentage + monospace metrics line
    let pct = format!("{}%", (fraction.clamp(0.0, 1.0) * 100.0).round() as u32);
    texts.push(TextDraw {
        rect: Rect::new(pad, 304.0, content_w - 64.0, 22.0),
        text: ellipsize_middle(detail, 42),
        size_pt: 11.5,
        weight: 400,
        color: p.ink_muted,
        align: TextAlign::Left,
        font: FontKind::Mono,
        multiline: false,
    });
    texts.push(TextDraw {
        rect: Rect::new(pad + content_w - 60.0, 304.0, 60.0, 22.0),
        text: pct,
        size_pt: 11.5,
        weight: 600,
        color: p.ink_secondary,
        align: TextAlign::Right,
        font: FontKind::Mono,
        multiline: false,
    });

    if matches!(model.screen, Screen::Installing { .. }) {
        draw_button(
            pm,
            texts,
            model,
            scale,
            p,
            ButtonSpec {
                rect: Rect::new((w - 128.0) * 0.5, 422.0, 128.0, 34.0),
                label: s.btn_cancel,
                primary: false,
                cid: ControlId::CancelInstall,
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_done(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    version: &str,
    edition: Edition,
    registered_default_browser: bool,
    p: Palette,
    s: Strings,
    scale: f32,
) {
    let w = WINDOW_WIDTH;
    let pad = 36.0;
    let content_w = w - pad * 2.0;

    texts.push(TextDraw {
        rect: Rect::new(pad, 188.0, content_w, 34.0),
        text: s.done_title.to_owned(),
        size_pt: 24.0,
        weight: 600,
        color: p.ink,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    texts.push(TextDraw {
        rect: Rect::new(pad, 226.0, content_w, 24.0),
        text: s.done_subtitle.to_owned(),
        size_pt: 12.5,
        weight: 400,
        color: p.ink_muted,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    let badge = if registered_default_browser {
        format!(
            "v{version} · {} · {}",
            edition.id().to_uppercase(),
            s.badge_default_apps
        )
    } else {
        format!("v{version} · {}", edition.id().to_uppercase())
    };
    draw_pill(pm, texts, scale, w * 0.5, 260.0, &badge, p);

    draw_button(
        pm,
        texts,
        model,
        scale,
        p,
        ButtonSpec {
            rect: Rect::new(pad, 314.0, content_w, 46.0),
            label: s.btn_launch,
            primary: true,
            cid: ControlId::PrimaryAction,
        },
    );

    draw_button(
        pm,
        texts,
        model,
        scale,
        p,
        ButtonSpec {
            rect: Rect::new(pad, 372.0, content_w, 40.0),
            label: s.btn_default_browser,
            primary: false,
            cid: ControlId::SetDefaultBrowser,
        },
    );

    let folder_rect = Rect::new((w - 160.0) * 0.5, 426.0, 160.0, 28.0);
    if model.hovered == Some(ControlId::OpenFolder) {
        fill_round_rect(pm, scale, folder_rect, 7.0, p.surface_subtle, 255);
    }
    texts.push(TextDraw {
        rect: folder_rect,
        text: s.btn_open_folder.to_owned(),
        size_pt: 12.5,
        weight: 500,
        color: p.ink_muted,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });
}

fn draw_failed(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    message: &str,
    p: Palette,
    s: Strings,
    scale: f32,
) {
    let w = WINDOW_WIDTH;
    let pad = 36.0;
    let content_w = w - pad * 2.0;

    texts.push(TextDraw {
        rect: Rect::new(pad, 188.0, content_w, 34.0),
        text: s.failed_title.to_owned(),
        size_pt: 23.0,
        weight: 600,
        color: p.ink,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    let err_box = Rect::new(pad, 236.0, content_w, 96.0);
    fill_round_rect(pm, scale, err_box, 10.0, p.surface, 255);
    stroke_round_rect(pm, scale, err_box, 10.0, 1.0, p.danger, 140);
    texts.push(TextDraw {
        rect: Rect::new(
            err_box.x + 14.0,
            err_box.y + 12.0,
            err_box.w - 28.0,
            err_box.h - 24.0,
        ),
        text: message.to_owned(),
        size_pt: 12.0,
        weight: 400,
        color: p.ink_secondary,
        align: TextAlign::Left,
        font: FontKind::Mono,
        multiline: true,
    });

    draw_button(
        pm,
        texts,
        model,
        scale,
        p,
        ButtonSpec {
            rect: Rect::new(pad, 354.0, content_w, 44.0),
            label: s.btn_retry,
            primary: true,
            cid: ControlId::RetryInstall,
        },
    );
    draw_button(
        pm,
        texts,
        model,
        scale,
        p,
        ButtonSpec {
            rect: Rect::new(pad, 408.0, content_w, 38.0),
            label: s.btn_choose_offline,
            primary: false,
            cid: ControlId::ChooseOfflineZip,
        },
    );
}

fn draw_uninstall_confirm(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    p: Palette,
    s: Strings,
    scale: f32,
) {
    let w = WINDOW_WIDTH;
    let pad = 36.0;
    let content_w = w - pad * 2.0;

    texts.push(TextDraw {
        rect: Rect::new(pad, 190.0, content_w, 34.0),
        text: s.uninstall_title.to_owned(),
        size_pt: 23.0,
        weight: 600,
        color: p.ink,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });
    texts.push(TextDraw {
        rect: Rect::new(pad, 228.0, content_w, 24.0),
        text: s.uninstall_subtitle.to_owned(),
        size_pt: 12.5,
        weight: 400,
        color: p.ink_muted,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    let card = Rect::new(pad, 286.0, content_w, 54.0);
    fill_round_rect(pm, scale, card, 10.0, p.surface, 255);
    stroke_round_rect(pm, scale, card, 10.0, 1.0, p.rule, 255);
    draw_checkbox(
        pm,
        texts,
        model,
        scale,
        p,
        CheckboxSpec {
            rect: Rect::new(pad + 16.0, 300.0, content_w - 32.0, 28.0),
            checked: model.remove_user_data,
            cid: ControlId::CheckRemoveData,
            label: s.opt_remove_data,
        },
    );

    // High-contrast danger action button for uninstall
    let btn = Rect::new(pad, 352.0, content_w, 46.0);
    let bg = if model.pressed == Some(ControlId::PrimaryAction) {
        0x9E202C
    } else if model.hovered == Some(ControlId::PrimaryAction) {
        0xB42634
    } else {
        p.danger
    };
    fill_round_rect(pm, scale, btn, 10.0, bg, 255);
    texts.push(TextDraw {
        rect: btn,
        text: s.btn_uninstall.to_owned(),
        size_pt: 14.0,
        weight: 600,
        color: 0xFFFFFF,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });
}

fn draw_uninstall_done(
    pm: &mut Pixmap,
    texts: &mut Vec<TextDraw>,
    model: &Model,
    p: Palette,
    s: Strings,
    scale: f32,
) {
    let w = WINDOW_WIDTH;
    let pad = 36.0;
    let content_w = w - pad * 2.0;

    texts.push(TextDraw {
        rect: Rect::new(pad, 194.0, content_w, 34.0),
        text: s.uninstall_done_title.to_owned(),
        size_pt: 23.0,
        weight: 600,
        color: p.ink,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });
    texts.push(TextDraw {
        rect: Rect::new(pad, 232.0, content_w, 24.0),
        text: s.uninstall_done_subtitle.to_owned(),
        size_pt: 13.0,
        weight: 400,
        color: p.ink_muted,
        align: TextAlign::Center,
        font: FontKind::Ui,
        multiline: false,
    });

    draw_button(
        pm,
        texts,
        model,
        scale,
        p,
        ButtonSpec {
            rect: Rect::new(pad, 342.0, content_w, 46.0),
            label: s.btn_close,
            primary: true,
            cid: ControlId::PrimaryAction,
        },
    );
}

fn ellipsize_middle(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars || max_chars < 6 {
        return s.to_owned();
    }
    let head = (max_chars - 1) / 2;
    let tail = max_chars - 1 - head;
    let mut out = String::with_capacity(s.len());
    for &c in &chars[..head] {
        out.push(c);
    }
    out.push('…');
    for &c in &chars[chars.len() - tail..] {
        out.push(c);
    }
    out
}
