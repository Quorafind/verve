//! Web Animations 1 / CSS Values 4 §11 composition (`replace` / `add` / `accumulate`) between an
//! underlying computed value and a keyframe value prior to interpolation.

use super::super::color::{color, srgb_text};
use super::super::syntax::{css_words, decimal, function_parts, split_outside, split_trimmed};
use super::super::transform::parse_angle_rad;
use super::complex::{
    computed_shadows, font_stretch_percent, parse_font_size_adjust_val, parse_font_style_deg,
    parse_rotate_axis_angle, parse_scale_triple, parse_transform_origin_triple,
    parse_translate_triple,
};
use super::endpoints;
use super::matrix3d::{
    Decomposed3D, decompose_3d, eval_transform_4x4, format_mat4, quat_from_axis_angle, quat_mul,
    quat_to_axis_angle, recompose_3d,
};
use super::{length_percentage, linear_px_pct_info, measured};

/// Keyframe / effect composite operation (Web Animations 1 §5.2.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Composite {
    #[default]
    Replace,
    Add,
    Accumulate,
}

impl Composite {
    pub(crate) fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "add" => Self::Add,
            "accumulate" => Self::Accumulate,
            _ => Self::Replace,
        }
    }

    pub(crate) fn from_keyframe_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "replace" => Some(Self::Replace),
            "add" => Some(Self::Add),
            "accumulate" => Some(Self::Accumulate),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::Add => "add",
            Self::Accumulate => "accumulate",
        }
    }
}

/// Combines `value` on top of `underlying` for `property` according to `op`.
#[allow(dead_code)]
pub(crate) fn composite_property(
    property: &str,
    underlying: &str,
    value: &str,
    op: Composite,
) -> String {
    composite_property_ex(property, underlying, value, op, false)
}

/// Like [`composite_property`], with CSS Values 5 `interpolate-size: allow-keywords` context.
pub(crate) fn composite_property_ex(
    property: &str,
    underlying: &str,
    value: &str,
    op: Composite,
    allow_keywords: bool,
) -> String {
    if op == Composite::Replace {
        return value.to_owned();
    }
    let (under, val) = (
        endpoints::computed(property, underlying),
        endpoints::computed(property, value),
    );
    let (under, val) = (under.as_ref(), val.as_ref());
    if under.is_empty() || val.is_empty() {
        return val.to_owned();
    }
    if let Some(cs) = super::super::calc_size::composite(property, under, val, op, allow_keywords) {
        return cs;
    }
    match property {
        "transform" => composite_transform(under, val, op),
        "transform-origin" => composite_transform_origin(under, val),
        "translate" => composite_translate(under, val),
        "scale" => composite_scale(under, val, op),
        "rotate" => composite_rotate(under, val, op),
        "box-shadow" => composite_shadows(under, val, op, true),
        "text-shadow" => composite_shadows(under, val, op, false),
        "filter" | "backdrop-filter" => composite_filters(under, val, op),
        "font-style" => composite_font_style(under, val),
        "font-size-adjust" => composite_font_size_adjust(under, val),
        "font-stretch" | "font-width" => composite_font_stretch(under, val),
        "font-palette" | "aspect-ratio" => None,
        "grid-template-columns" | "grid-template-rows" => {
            super::grid::composite_grid_template(under, val)
        }
        _ if endpoints::never_moves(property, under, val) => None,
        _ => match endpoints::alike(property, under, val, 0.) {
            Some((under, val)) => composite_generic(&under, &val),
            None => composite_generic(under, val),
        },
    }
    .unwrap_or_else(|| val.to_owned())
}

fn add_px_pct(a: &str, b: &str) -> Option<String> {
    if let (Some((va, ua)), Some((vb, ub))) = (measured(a), measured(b))
        && (ua == ub || (ua.is_empty() && va == 0.) || (ub.is_empty() && vb == 0.))
    {
        let unit = if ua.is_empty() { ub } else { ua };
        return Some(format!("{}{unit}", decimal(va + vb)));
    }
    if let (Some(aa), Some(ab)) = (parse_angle_rad(a), parse_angle_rad(b)) {
        return Some(format!("{}deg", decimal((aa + ab).to_degrees())));
    }
    let (apx, apct, a_has_pct) = linear_px_pct_info(a)?;
    let (bpx, bpct, b_has_pct) = linear_px_pct_info(b)?;
    Some(length_percentage(
        apx + bpx,
        apct + bpct,
        a_has_pct || b_has_pct,
    ))
}

fn add_colors(under: &str, val: &str) -> Option<String> {
    let a = color(under)?;
    let b = color(val)?;
    let alpha = (a[3] + b[3]).clamp(0., 1.);
    if alpha < 1e-6 {
        return Some(srgb_text(0., 0., 0., 0.));
    }
    let ch = |i: usize| ((a[i] * a[3] + b[i] * b[3]) / alpha).clamp(0., 1.);
    Some(srgb_text(ch(0), ch(1), ch(2), alpha))
}

fn composite_generic(under: &str, val: &str) -> Option<String> {
    if let (Ok(a), Ok(b)) = (under.parse::<f32>(), val.parse::<f32>())
        && a.is_finite()
        && b.is_finite()
    {
        return Some(decimal(a + b));
    }
    if let Some(sum) = add_px_pct(under, val) {
        return Some(sum);
    }
    if let Some(col) = add_colors(under, val) {
        return Some(col);
    }
    composite_structure(under, val)
}

/// Lists, and functions of the same name, whose parts line up: each is added to its fellow, and
/// a word is only added to itself. `circle(10px at 0% 0%)` and `circle(5px at 50% 0%)` are
/// `circle(15px at 50% 0%)`.
fn composite_structure(under: &str, val: &str) -> Option<String> {
    if under == val && !under.contains(|c: char| c.is_ascii_digit()) {
        return Some(under.to_owned());
    }
    for separator in [',', ' '] {
        let split = |text| match separator {
            ',' => split_trimmed(text, ','),
            _ => css_words(text),
        };
        let (a, b) = (split(under), split(val));
        if a.len() > 1 || b.len() > 1 {
            if a.len() != b.len() {
                return None;
            }
            let parts: Option<Vec<String>> = a
                .iter()
                .zip(&b)
                .map(|(a, b)| composite_generic(a, b))
                .collect();
            return Some(parts?.join(if separator == ',' { ", " } else { " " }));
        }
    }
    let ((name, a), (other, b)) = (function_parts(under)?, function_parts(val)?);
    name.eq_ignore_ascii_case(other).then_some(())?;
    Some(format!("{name}({})", composite_generic(a, b)?))
}

fn composite_font_style(under: &str, val: &str) -> Option<String> {
    let a = parse_font_style_deg(under)?;
    let b = parse_font_style_deg(val)?;
    let deg = (a + b).clamp(-90., 90.);
    if deg.abs() < 1e-4 {
        Some("normal".to_owned())
    } else {
        Some(format!("oblique {}deg", decimal(deg)))
    }
}

fn composite_transform_origin(under: &str, val: &str) -> Option<String> {
    let a = parse_transform_origin_triple(under)?;
    let b = parse_transform_origin_triple(val)?;
    let x = add_px_pct(&a[0], &b[0])?;
    let y = add_px_pct(&a[1], &b[1])?;
    let z = add_px_pct(&a[2], &b[2])?;
    let zero = |s: &str| matches!(s.trim(), "0" | "0px" | "-0px");
    if zero(&z) {
        Some(format!("{x} {y}"))
    } else {
        Some(format!("{x} {y} {z}"))
    }
}

fn composite_font_size_adjust(under: &str, val: &str) -> Option<String> {
    let (ma, a) = parse_font_size_adjust_val(under)?;
    let (mb, b) = parse_font_size_adjust_val(val)?;
    if ma != mb {
        return None;
    }
    let v = (a + b).max(0.);
    if ma == "ex-height" {
        Some(decimal(v))
    } else {
        Some(format!("{ma} {}", decimal(v)))
    }
}

fn composite_font_stretch(under: &str, val: &str) -> Option<String> {
    let a = font_stretch_percent(under)?;
    let b = font_stretch_percent(val)?;
    Some(format!("{}%", decimal((a + b).max(0.))))
}

fn composite_translate(under: &str, val: &str) -> Option<String> {
    let a = parse_translate_triple(under)?;
    let b = parse_translate_triple(val)?;
    let x = add_px_pct(a[0], b[0])?;
    let y = add_px_pct(a[1], b[1])?;
    let z = add_px_pct(a[2], b[2])?;
    let zero = |s: &str| matches!(s.trim(), "0" | "0px" | "-0px");
    if !zero(&z) {
        Some(format!("{x} {y} {z}"))
    } else if zero(&y) {
        Some(x)
    } else {
        Some(format!("{x} {y}"))
    }
}

fn composite_scale(under: &str, val: &str, op: Composite) -> Option<String> {
    let a = parse_scale_triple(under)?;
    let b = parse_scale_triple(val)?;
    let [sx, sy, sz] = match op {
        Composite::Add => [a[0] * b[0], a[1] * b[1], a[2] * b[2]],
        Composite::Accumulate => [a[0] + b[0] - 1., a[1] + b[1] - 1., a[2] + b[2] - 1.],
        Composite::Replace => b,
    };
    if (sz - 1.).abs() > 1e-5 {
        Some(format!("{} {} {}", decimal(sx), decimal(sy), decimal(sz)))
    } else if (sx - sy).abs() < 1e-5 {
        Some(decimal(sx))
    } else {
        Some(format!("{} {}", decimal(sx), decimal(sy)))
    }
}

fn composite_rotate(under: &str, val: &str, _op: Composite) -> Option<String> {
    let (ax_a, deg_a) = parse_rotate_axis_angle(under)?;
    let (ax_b, deg_b) = parse_rotate_axis_angle(val)?;
    let is_z = |ax: [f32; 3]| ax[0].abs() < 1e-5 && ax[1].abs() < 1e-5 && (ax[2] - 1.).abs() < 1e-5;
    let same_axis = (ax_a[0] - ax_b[0]).abs() < 1e-4
        && (ax_a[1] - ax_b[1]).abs() < 1e-4
        && (ax_a[2] - ax_b[2]).abs() < 1e-4;
    if same_axis || deg_a.abs() < 1e-5 || deg_b.abs() < 1e-5 {
        let axis = if deg_a.abs() < 1e-5 { ax_b } else { ax_a };
        let deg = deg_a + deg_b;
        if is_z(axis) {
            return Some(format!("{}deg", decimal(deg)));
        }
        return Some(format!(
            "{} {} {} {}deg",
            decimal(axis[0]),
            decimal(axis[1]),
            decimal(axis[2]),
            decimal(deg)
        ));
    }
    let qa = quat_from_axis_angle(
        [f64::from(ax_a[0]), f64::from(ax_a[1]), f64::from(ax_a[2])],
        f64::from(deg_a).to_radians(),
    );
    let qb = quat_from_axis_angle(
        [f64::from(ax_b[0]), f64::from(ax_b[1]), f64::from(ax_b[2])],
        f64::from(deg_b).to_radians(),
    );
    let (axis, rad) = quat_to_axis_angle(quat_mul(qa, qb));
    let deg = rad.to_degrees() as f32;
    let ax32 = [axis[0] as f32, axis[1] as f32, axis[2] as f32];
    if is_z(ax32) {
        Some(format!("{}deg", decimal(deg)))
    } else {
        Some(format!(
            "{} {} {} {}deg",
            decimal(ax32[0]),
            decimal(ax32[1]),
            decimal(ax32[2]),
            decimal(deg)
        ))
    }
}

fn composite_transform(under: &str, val: &str, op: Composite) -> Option<String> {
    if under.eq_ignore_ascii_case("none") {
        return Some(val.to_owned());
    }
    if val.eq_ignore_ascii_case("none") {
        return Some(under.to_owned());
    }
    if op == Composite::Add {
        // Per CSS Transforms 1/2, `add` composition concatenates transform lists so matching
        // prefixes (and percentages / perspective clamping) interpolate pairwise.
        return Some(format!("{under} {val}"));
    }
    // Accumulate: matching single functions accumulate argument-wise (1-based for scale);
    // otherwise decompose and accumulate components.
    if let Some(matched) = accumulate_transform_lists(under, val) {
        return Some(matched);
    }
    let ma = eval_transform_4x4(under, None, 16., 16.)?;
    let mb = eval_transform_4x4(val, None, 16., 16.)?;
    let da = decompose_3d(ma)?;
    let db = decompose_3d(mb)?;
    let out = recompose_3d(Decomposed3D {
        translate: [
            da.translate[0] + db.translate[0],
            da.translate[1] + db.translate[1],
            da.translate[2] + db.translate[2],
        ],
        scale: [
            da.scale[0] + db.scale[0] - 1.,
            da.scale[1] + db.scale[1] - 1.,
            da.scale[2] + db.scale[2] - 1.,
        ],
        skew: [
            da.skew[0] + db.skew[0],
            da.skew[1] + db.skew[1],
            da.skew[2] + db.skew[2],
        ],
        perspective: [
            da.perspective[0] + db.perspective[0],
            da.perspective[1] + db.perspective[1],
            da.perspective[2] + db.perspective[2],
            da.perspective[3] + db.perspective[3] - 1.,
        ],
        quat: quat_mul(da.quat, db.quat),
    });
    Some(format_mat4(out))
}

fn accumulate_transform_lists(under: &str, val: &str) -> Option<String> {
    let wa = css_words(under);
    let wb = css_words(val);
    if wa.len() != wb.len() {
        return None;
    }
    let mut out = Vec::with_capacity(wa.len());
    for (fa, fb) in wa.iter().zip(&wb) {
        let ((na, ia), (nb, ib)) = (function_parts(fa)?, function_parts(fb)?);
        let la = na.to_ascii_lowercase();
        let lb = nb.to_ascii_lowercase();
        if la != lb
            || matches!(
                la.as_str(),
                "matrix" | "matrix3d" | "perspective" | "rotate3d"
            )
        {
            return None;
        }
        let args_a = split_outside(ia, ',');
        let args_b = split_outside(ib, ',');
        if args_a.len() != args_b.len() {
            return None;
        }
        let is_one_based = matches!(
            la.as_str(),
            "scale" | "scalex" | "scaley" | "scalez" | "scale3d"
        );
        let mut combined = Vec::with_capacity(args_a.len());
        for (aa, ab) in args_a.iter().zip(&args_b) {
            if is_one_based {
                let va = parse_num_or_pct(aa)?;
                let vb = parse_num_or_pct(ab)?;
                combined.push(decimal(va + vb - 1.));
            } else {
                combined.push(add_px_pct(aa.trim(), ab.trim())?);
            }
        }
        out.push(format!("{na}({})", combined.join(", ")));
    }
    Some(out.join(" "))
}

fn parse_num_or_pct(s: &str) -> Option<f32> {
    let t = s.trim();
    if let Some(p) = t.strip_suffix('%') {
        p.trim().parse::<f32>().ok().map(|v| v / 100.)
    } else {
        t.parse::<f32>().ok()
    }
}

fn composite_shadows(under: &str, val: &str, op: Composite, has_spread: bool) -> Option<String> {
    let property = if has_spread {
        "box-shadow"
    } else {
        "text-shadow"
    };
    let u = computed_shadows(property, under, "rgb(0, 0, 0)")?;
    let v = computed_shadows(property, val, "rgb(0, 0, 0)")?;
    if u == "none" {
        return Some(v);
    }
    if v == "none" {
        return Some(u);
    }
    if op == Composite::Add {
        return Some(format!("{u}, {v}"));
    }
    // Accumulate: pairwise add matching layers.
    let la = split_trimmed(&u, ',');
    let lb = split_trimmed(&v, ',');
    let count = la.len().max(lb.len());
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        match (la.get(i), lb.get(i)) {
            (Some(sa), Some(sb)) => out.push(accumulate_shadow_layer(sa, sb, has_spread)?),
            (Some(sa), None) => out.push((*sa).to_owned()),
            (None, Some(sb)) => out.push((*sb).to_owned()),
            (None, None) => unreachable!(),
        }
    }
    Some(out.join(", "))
}

fn accumulate_shadow_layer(a: &str, b: &str, has_spread: bool) -> Option<String> {
    let wa = css_words(a);
    let wb = css_words(b);
    let inset_a = wa.last().is_some_and(|w| w.eq_ignore_ascii_case("inset"));
    let inset_b = wb.last().is_some_and(|w| w.eq_ignore_ascii_case("inset"));
    if inset_a != inset_b {
        return None;
    }
    let col = add_colors(wa.first()?, wb.first()?)?;
    let x = add_px_pct(wa.get(1)?, wb.get(1)?)?;
    let y = add_px_pct(wa.get(2)?, wb.get(2)?)?;
    let blur = add_px_pct(wa.get(3)?, wb.get(3)?)?;
    if has_spread {
        let spread = add_px_pct(wa.get(4)?, wb.get(4)?)?;
        let suffix = if inset_a { " inset" } else { "" };
        Some(format!("{col} {x} {y} {blur} {spread}{suffix}"))
    } else {
        Some(format!("{col} {x} {y} {blur}"))
    }
}

fn composite_filters(under: &str, val: &str, op: Composite) -> Option<String> {
    if under.eq_ignore_ascii_case("none") {
        return Some(val.to_owned());
    }
    if val.eq_ignore_ascii_case("none") {
        return Some(under.to_owned());
    }
    if op == Composite::Add {
        return Some(format!("{under} {val}"));
    }
    let wa = css_words(under);
    let wb = css_words(val);
    if wa.len() != wb.len() {
        return None;
    }
    let mut out = Vec::with_capacity(wa.len());
    for (fa, fb) in wa.iter().zip(&wb) {
        let ((na, ia), (nb, ib)) = (function_parts(fa)?, function_parts(fb)?);
        let la = na.to_ascii_lowercase();
        if la != nb.to_ascii_lowercase() {
            return None;
        }
        let one_based = matches!(
            la.as_str(),
            "brightness" | "contrast" | "saturate" | "opacity"
        );
        let arg = if one_based {
            let va = parse_num_or_pct(ia)?;
            let vb = parse_num_or_pct(ib)?;
            decimal(va + vb - 1.)
        } else {
            add_px_pct(ia.trim(), ib.trim())?
        };
        // Held to what the filter takes once it has moved, not before.
        out.push(format!("{na}({arg})"));
    }
    Some(out.join(" "))
}
