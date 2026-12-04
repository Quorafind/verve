//! `DOMMatrix`, `DOMPoint` and `DOMRect` (and their read-only twins), and the `simple_class` that
//! the small value classes of the platform are made with.

use boa_engine::{
    JsObject, JsResult, JsString, JsValue, NativeFunction, js_string,
    object::FunctionObjectBuilder, property::Attribute,
};
use verve::native::{self, arg, function, get, js_text, list_of, type_error};

use crate::bind::{
    Accessor, Kind, Method, WebIdlClass, constructor_of, handle_instance, native_instance, set,
    webidl_class,
};
use boa_engine::Context;

/// A matrix's sixteen numbers, column by column as CSS writes them (`m11`, `m12`, … `m44`).
pub(crate) type Matrix = [f64; 16];

const IDENTITY: Matrix = [
    1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
];

const MATRIX_NAMES: [&str; 16] = [
    "m11", "m12", "m13", "m14", "m21", "m22", "m23", "m24", "m31", "m32", "m33", "m34", "m41",
    "m42", "m43", "m44",
];

/// `a`·`b`, as CSS composes transforms: `b` applied first.
fn multiply(a: &Matrix, b: &Matrix) -> Matrix {
    let mut out = [0.; 16];
    for column in 0..4 {
        for row in 0..4 {
            out[column * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[column * 4 + k]).sum();
        }
    }
    out
}

fn invert(m: &Matrix) -> Option<Matrix> {
    let mut inv = [0.; 16];
    inv[0] = m[5] * m[10] * m[15] - m[5] * m[11] * m[14] - m[9] * m[6] * m[15]
        + m[9] * m[7] * m[14]
        + m[13] * m[6] * m[11]
        - m[13] * m[7] * m[10];
    inv[4] = -m[4] * m[10] * m[15] + m[4] * m[11] * m[14] + m[8] * m[6] * m[15]
        - m[8] * m[7] * m[14]
        - m[12] * m[6] * m[11]
        + m[12] * m[7] * m[10];
    inv[8] = m[4] * m[9] * m[15] - m[4] * m[11] * m[13] - m[8] * m[5] * m[15]
        + m[8] * m[7] * m[13]
        + m[12] * m[5] * m[11]
        - m[12] * m[7] * m[9];
    inv[12] = -m[4] * m[9] * m[14] + m[4] * m[10] * m[13] + m[8] * m[5] * m[14]
        - m[8] * m[6] * m[13]
        - m[12] * m[5] * m[10]
        + m[12] * m[6] * m[9];
    inv[1] = -m[1] * m[10] * m[15] + m[1] * m[11] * m[14] + m[9] * m[2] * m[15]
        - m[9] * m[3] * m[14]
        - m[13] * m[2] * m[11]
        + m[13] * m[3] * m[10];
    inv[5] = m[0] * m[10] * m[15] - m[0] * m[11] * m[14] - m[8] * m[2] * m[15]
        + m[8] * m[3] * m[14]
        + m[12] * m[2] * m[11]
        - m[12] * m[3] * m[10];
    inv[9] = -m[0] * m[9] * m[15] + m[0] * m[11] * m[13] + m[8] * m[1] * m[15]
        - m[8] * m[3] * m[13]
        - m[12] * m[1] * m[11]
        + m[12] * m[3] * m[9];
    inv[13] = m[0] * m[9] * m[14] - m[0] * m[10] * m[13] - m[8] * m[1] * m[14]
        + m[8] * m[2] * m[13]
        + m[12] * m[1] * m[10]
        - m[12] * m[2] * m[9];
    inv[2] = m[1] * m[6] * m[15] - m[1] * m[7] * m[14] - m[5] * m[2] * m[15]
        + m[5] * m[3] * m[14]
        + m[13] * m[2] * m[7]
        - m[13] * m[3] * m[6];
    inv[6] = -m[0] * m[6] * m[15] + m[0] * m[7] * m[14] + m[4] * m[2] * m[15]
        - m[4] * m[3] * m[14]
        - m[12] * m[2] * m[7]
        + m[12] * m[3] * m[6];
    inv[10] = m[0] * m[5] * m[15] - m[0] * m[7] * m[13] - m[4] * m[1] * m[15]
        + m[4] * m[3] * m[13]
        + m[12] * m[1] * m[7]
        - m[12] * m[3] * m[5];
    inv[14] = -m[0] * m[5] * m[14] + m[0] * m[6] * m[13] + m[4] * m[1] * m[14]
        - m[4] * m[2] * m[13]
        - m[12] * m[1] * m[6]
        + m[12] * m[2] * m[5];
    inv[3] = -m[1] * m[6] * m[11] + m[1] * m[7] * m[10] + m[5] * m[2] * m[11]
        - m[5] * m[3] * m[10]
        - m[9] * m[2] * m[7]
        + m[9] * m[3] * m[6];
    inv[7] = m[0] * m[6] * m[11] - m[0] * m[7] * m[10] - m[4] * m[2] * m[11]
        + m[4] * m[3] * m[10]
        + m[8] * m[2] * m[7]
        - m[8] * m[3] * m[6];
    inv[11] = -m[0] * m[5] * m[11] + m[0] * m[7] * m[9] + m[4] * m[1] * m[11]
        - m[4] * m[3] * m[9]
        - m[8] * m[1] * m[7]
        + m[8] * m[3] * m[5];
    inv[15] = m[0] * m[5] * m[10] - m[0] * m[6] * m[9] - m[4] * m[1] * m[10]
        + m[4] * m[2] * m[9]
        + m[8] * m[1] * m[6]
        - m[8] * m[2] * m[5];
    let det = m[0] * inv[0] + m[1] * inv[4] + m[2] * inv[8] + m[3] * inv[12];
    if det.abs() < f64::EPSILON {
        return None;
    }
    Some(inv.map(|v| v / det))
}

pub(crate) fn matrix_of(value: &JsValue, context: &mut Context) -> JsResult<Matrix> {
    let mut out = [0.; 16];
    for (i, name) in MATRIX_NAMES.iter().enumerate() {
        out[i] = get(value, name, context)?.to_number(context)?;
    }
    Ok(out)
}

/// Reads a matrix from what `new DOMMatrix(init)` is given: six numbers, sixteen, or a CSS
/// transform list of `matrix()`, `translate()`, `scale()` and `rotate()`.
fn matrix_from_init(init: &JsValue, context: &mut Context) -> JsResult<Matrix> {
    if init.is_undefined() {
        return Ok(IDENTITY);
    }
    if let Some(text_value) = init.as_string() {
        return Ok(parse_transform(&text_value.to_std_string_escaped()));
    }
    let length = get(init, "length", context)?;
    if length.is_undefined() {
        return matrix_of(init, context).or(Ok(IDENTITY));
    }
    let numbers: Vec<f64> = list_of(init, context)?
        .into_iter()
        .map(|v| v.to_number(context))
        .collect::<JsResult<_>>()?;
    Ok(match numbers.len() {
        6 => from_2d(
            numbers[0], numbers[1], numbers[2], numbers[3], numbers[4], numbers[5],
        ),
        16 => {
            let mut out = [0.; 16];
            out.copy_from_slice(&numbers);
            out
        }
        _ => {
            return Err(type_error(
                "Failed to construct 'DOMMatrix': The sequence must contain 6 elements for a 2D matrix or 16 elements for a 3D matrix.",
            ));
        }
    })
}

pub(crate) fn from_2d(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) -> Matrix {
    [a, b, 0., 0., c, d, 0., 0., 0., 0., 1., 0., e, f, 0., 1.]
}

fn translation(x: f64, y: f64, z: f64) -> Matrix {
    [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., x, y, z, 1.]
}

fn scaling(x: f64, y: f64, z: f64) -> Matrix {
    [x, 0., 0., 0., 0., y, 0., 0., 0., 0., z, 0., 0., 0., 0., 1.]
}

fn rotation_z(degrees: f64) -> Matrix {
    let (sin, cos) = degrees.to_radians().sin_cos();
    from_2d(cos, sin, -sin, cos, 0., 0.)
}

fn parse_transform(text: &str) -> Matrix {
    let mut out = IDENTITY;
    for part in text.split(')') {
        let Some((name, arguments)) = part.split_once('(') else {
            continue;
        };
        let numbers: Vec<f64> = arguments
            .split([',', ' '])
            .filter(|n| !n.is_empty())
            .filter_map(|n| {
                n.trim_end_matches("px")
                    .trim_end_matches("deg")
                    .parse()
                    .ok()
            })
            .collect();
        let n = |i: usize, default: f64| numbers.get(i).copied().unwrap_or(default);
        let step = match name.trim() {
            "matrix" if numbers.len() == 6 => {
                from_2d(n(0, 1.), n(1, 0.), n(2, 0.), n(3, 1.), n(4, 0.), n(5, 0.))
            }
            "translate" => translation(n(0, 0.), n(1, 0.), 0.),
            "translateX" => translation(n(0, 0.), 0., 0.),
            "translateY" => translation(0., n(0, 0.), 0.),
            "scale" => scaling(n(0, 1.), n(1, n(0, 1.)), 1.),
            "scaleX" => scaling(n(0, 1.), 1., 1.),
            "scaleY" => scaling(1., n(0, 1.), 1.),
            "rotate" | "rotateZ" => rotation_z(n(0, 0.)),
            _ => continue,
        };
        out = multiply(&out, &step);
    }
    out
}

fn set_matrix(object: &JsObject, m: &Matrix, context: &mut Context) -> JsResult<()> {
    for (i, name) in MATRIX_NAMES.iter().enumerate() {
        set(object, name, m[i], context)?;
    }
    for (name, i) in [("a", 0), ("b", 1), ("c", 4), ("d", 5), ("e", 12), ("f", 13)] {
        set(object, name, m[i], context)?;
    }
    let is_2d = m[2] == 0.
        && m[3] == 0.
        && m[6] == 0.
        && m[7] == 0.
        && m[8] == 0.
        && m[9] == 0.
        && m[10] == 1.
        && m[11] == 0.
        && m[14] == 0.
        && m[15] == 1.;
    set(object, "is2D", is_2d, context)?;
    set(object, "isIdentity", *m == IDENTITY, context)?;
    Ok(())
}

pub(crate) fn make_matrix(context: &mut Context, m: &Matrix) -> JsResult<JsValue> {
    let object = native_instance(context, "DOMMatrix", Kind::Plain, 0);
    set_matrix(&object, m, context)?;
    Ok(object.into())
}

pub fn identity_matrix(context: &mut Context) -> JsResult<JsValue> {
    make_matrix(context, &IDENTITY)
}

fn construct_matrix(
    new_target: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let m = matrix_from_init(&arg(args, 0), context)?;
    let object = handle_instance(new_target, Kind::Plain, 0, context)?;
    set_matrix(&object, &m, context)?;
    Ok(object.into())
}

fn number_arg(
    args: &[JsValue],
    index: usize,
    default: f64,
    context: &mut Context,
) -> JsResult<f64> {
    let value = arg(args, index);
    if value.is_undefined() {
        Ok(default)
    } else {
        value.to_number(context)
    }
}

fn matrix_step(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    name: &str,
) -> JsResult<Matrix> {
    let m = matrix_of(this, context)?;
    Ok(match name {
        "multiply" => multiply(&m, &matrix_from_init(&arg(args, 0), context)?),
        "preMultiply" => multiply(&matrix_from_init(&arg(args, 0), context)?, &m),
        "translate" => multiply(
            &m,
            &translation(
                number_arg(args, 0, 0., context)?,
                number_arg(args, 1, 0., context)?,
                number_arg(args, 2, 0., context)?,
            ),
        ),
        "scale" => {
            let x = number_arg(args, 0, 1., context)?;
            let y = number_arg(args, 1, x, context)?;
            let z = number_arg(args, 2, 1., context)?;
            let (ox, oy) = (
                number_arg(args, 3, 0., context)?,
                number_arg(args, 4, 0., context)?,
            );
            let moved = multiply(&m, &translation(ox, oy, 0.));
            let scaled = multiply(&moved, &scaling(x, y, z));
            multiply(&scaled, &translation(-ox, -oy, 0.))
        }
        "scaleNonUniform" => multiply(
            &m,
            &scaling(
                number_arg(args, 0, 1., context)?,
                number_arg(args, 1, 1., context)?,
                1.,
            ),
        ),
        "rotate" => {
            let angle = if arg(args, 1).is_undefined() {
                number_arg(args, 0, 0., context)?
            } else {
                number_arg(args, 2, 0., context)?
            };
            multiply(&m, &rotation_z(angle))
        }
        "skewX" => {
            let t = number_arg(args, 0, 0., context)?.to_radians().tan();
            multiply(&m, &from_2d(1., 0., t, 1., 0., 0.))
        }
        "skewY" => {
            let t = number_arg(args, 0, 0., context)?.to_radians().tan();
            multiply(&m, &from_2d(1., t, 0., 1., 0., 0.))
        }
        "flipX" => multiply(&m, &scaling(-1., 1., 1.)),
        "flipY" => multiply(&m, &scaling(1., -1., 1.)),
        "inverse" => invert(&m).unwrap_or([f64::NAN; 16]),
        _ => m,
    })
}

const MATRIX_STEPS: &[&str] = &[
    "multiply",
    "preMultiply",
    "translate",
    "scale",
    "scaleNonUniform",
    "rotate",
    "skewX",
    "skewY",
    "flipX",
    "flipY",
    "inverse",
];

pub(in crate::bind) fn simple_class(
    context: &mut Context,
    name: &'static str,
    construct: boa_engine::native_function::NativeFunctionPointer,
    parent: Option<&str>,
    methods: &[Method],
    accessors: &[Accessor],
    global: bool,
) -> JsResult<JsObject> {
    Ok(webidl_class(
        context,
        WebIdlClass {
            name,
            length: 0,
            construct,
            parent,
            methods,
            accessors,
            statics: &[],
            global,
        },
    )?
    .1)
}

pub(super) fn install_geometry(context: &mut Context) -> JsResult<()> {
    install_matrix(context)?;
    install_point(context)?;
    install_rect(context)?;
    Ok(())
}

fn install_matrix(context: &mut Context) -> JsResult<()> {
    let prototype = simple_class(
        context,
        "DOMMatrixReadOnly",
        construct_matrix,
        None,
        &[],
        &[],
        true,
    )?;
    let own = simple_class(
        context,
        "DOMMatrix",
        construct_matrix,
        Some("DOMMatrixReadOnly"),
        &[],
        &[],
        true,
    )?;
    install_matrix_steps(context, &prototype, &own)?;
    install_matrix_methods(context, &prototype)?;
    install_matrix_statics(context)?;
    Ok(())
}

fn install_matrix_steps(
    context: &mut Context,
    prototype: &JsObject,
    own: &JsObject,
) -> JsResult<()> {
    let realm = context.realm().clone();
    for name in MATRIX_STEPS {
        let name: &'static str = name;
        let answer = FunctionObjectBuilder::new(
            &realm,
            NativeFunction::from_copy_closure(move |this, args, cx| {
                let m = matrix_step(this, args, cx, name)?;
                make_matrix(cx, &m)
            }),
        )
        .name(JsString::from(name))
        .build_in(context.heap_mut());
        set(prototype, name, answer, context)?;
        let self_name = format!("{}Self", if name == "inverse" { "invert" } else { name });
        let in_place = FunctionObjectBuilder::new(
            &realm,
            NativeFunction::from_copy_closure(move |this, args, cx| {
                let m = matrix_step(this, args, cx, name)?;
                if let Some(object) = this.as_object() {
                    set_matrix(&object, &m, cx)?;
                }
                Ok(this.clone())
            }),
        )
        .name(JsString::from(self_name.as_str()))
        .build_in(context.heap_mut());
        set(own, &self_name, in_place, context)?;
    }
    Ok(())
}

fn install_matrix_methods(context: &mut Context, prototype: &JsObject) -> JsResult<()> {
    let methods: &[Method] = &[
        ("transformPoint", 1, |this, args, cx| {
            let m = matrix_of(this, cx)?;
            let point = arg(args, 0);
            let read = |key: &str, default: f64, cx: &mut Context| -> JsResult<f64> {
                let v = get(&point, key, cx)?;
                if v.is_undefined() {
                    Ok(default)
                } else {
                    v.to_number(cx)
                }
            };
            let (x, y, z, w) = (
                read("x", 0., cx)?,
                read("y", 0., cx)?,
                read("z", 0., cx)?,
                read("w", 1., cx)?,
            );
            let out = [
                m[0] * x + m[4] * y + m[8] * z + m[12] * w,
                m[1] * x + m[5] * y + m[9] * z + m[13] * w,
                m[2] * x + m[6] * y + m[10] * z + m[14] * w,
                m[3] * x + m[7] * y + m[11] * z + m[15] * w,
            ];
            make_point(cx, out)
        }),
        ("toFloat32Array", 0, |this, _, cx| {
            let m = matrix_of(this, cx)?;
            Ok(
                boa_engine::object::builtins::JsFloat32Array::from_iter(m.map(|v| v as f32), cx)?
                    .into(),
            )
        }),
        ("toFloat64Array", 0, |this, _, cx| {
            let m = matrix_of(this, cx)?;
            Ok(boa_engine::object::builtins::JsFloat64Array::from_iter(m, cx)?.into())
        }),
        ("toString", 0, |this, _, cx| {
            let m = matrix_of(this, cx)?;
            let is_2d = get(this, "is2D", cx)?.to_boolean();
            Ok(js_text(&if is_2d {
                format!(
                    "matrix({}, {}, {}, {}, {}, {})",
                    m[0], m[1], m[4], m[5], m[12], m[13]
                )
            } else {
                format!(
                    "matrix3d({})",
                    m.iter().map(f64::to_string).collect::<Vec<_>>().join(", ")
                )
            }))
        }),
        ("toJSON", 0, |this, _, cx| {
            let m = matrix_of(this, cx)?;
            let out = native::object(cx);
            set_matrix(&out, &m, cx)?;
            Ok(out.into())
        }),
    ];
    for (name, length, f) in methods {
        let made = function(context, name, *length, *f);
        set(prototype, name, made, context)?;
    }
    Ok(())
}

fn install_matrix_statics(context: &mut Context) -> JsResult<()> {
    for owner in ["DOMMatrixReadOnly", "DOMMatrix"] {
        if let Some(constructor) = constructor_of(context, owner) {
            let from = function(context, "fromMatrix", 1, |_, args, cx| {
                let m = matrix_from_init(&arg(args, 0), cx)?;
                make_matrix(cx, &m)
            });
            set(&constructor, "fromMatrix", from.clone(), context)?;
            set(&constructor, "fromFloat32Array", from.clone(), context)?;
            set(&constructor, "fromFloat64Array", from, context)?;
        }
    }
    let matrix = constructor_of(context, "DOMMatrix").map_or(JsValue::undefined(), JsValue::from);
    context.register_global_property(
        js_string!("WebKitCSSMatrix"),
        matrix,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;
    Ok(())
}

fn install_point(context: &mut Context) -> JsResult<()> {
    simple_class(
        context,
        "DOMPointReadOnly",
        construct_point,
        None,
        &[
            ("matrixTransform", 1, |this, args, cx| {
                crate::bind::call_method(
                    &arg(args, 0),
                    "transformPoint",
                    std::slice::from_ref(this),
                    cx,
                )
            }),
            ("toJSON", 0, |this, _, cx| {
                let out = native::object(cx);
                for key in ["x", "y", "z", "w"] {
                    let value = get(this, key, cx)?;
                    set(&out, key, value, cx)?;
                }
                Ok(out.into())
            }),
        ],
        &[],
        true,
    )?;
    simple_class(
        context,
        "DOMPoint",
        construct_point,
        Some("DOMPointReadOnly"),
        &[],
        &[],
        true,
    )?;
    Ok(())
}

fn install_rect(context: &mut Context) -> JsResult<()> {
    simple_class(
        context,
        "DOMRectReadOnly",
        construct_rect,
        None,
        &[("toJSON", 0, |this, _, cx| {
            let out = native::object(cx);
            for key in [
                "x", "y", "width", "height", "top", "right", "bottom", "left",
            ] {
                let value = get(this, key, cx)?;
                set(&out, key, value, cx)?;
            }
            Ok(out.into())
        })],
        &[],
        true,
    )?;
    simple_class(
        context,
        "DOMRect",
        construct_rect,
        Some("DOMRectReadOnly"),
        &[],
        &[],
        true,
    )?;
    if let Some(constructor) = constructor_of(context, "DOMRect") {
        let from = function(context, "fromRect", 1, |_, args, cx| {
            let given = arg(args, 0);
            let mut numbers = [0.; 4];
            for (i, key) in ["x", "y", "width", "height"].iter().enumerate() {
                let v = get(&given, key, cx)?;
                numbers[i] = if v.is_undefined() {
                    0.
                } else {
                    v.to_number(cx)?
                };
            }
            make_rect(cx, numbers)
        });
        set(&constructor, "fromRect", from, context)?;
    }
    Ok(())
}

fn make_point(context: &mut Context, [x, y, z, w]: [f64; 4]) -> JsResult<JsValue> {
    let object = native_instance(context, "DOMPoint", Kind::Plain, 0);
    for (key, value) in [("x", x), ("y", y), ("z", z), ("w", w)] {
        set(&object, key, value, context)?;
    }
    Ok(object.into())
}

pub fn new_point(context: &mut Context) -> JsResult<JsValue> {
    make_point(context, [0., 0., 0., 1.])
}

fn construct_point(
    new_target: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let object = handle_instance(new_target, Kind::Plain, 0, context)?;
    for (i, (key, default)) in [("x", 0.), ("y", 0.), ("z", 0.), ("w", 1.)]
        .into_iter()
        .enumerate()
    {
        let value = number_arg(args, i, default, context)?;
        set(&object, key, value, context)?;
    }
    Ok(object.into())
}

fn set_rect(
    object: &JsObject,
    [x, y, width, height]: [f64; 4],
    context: &mut Context,
) -> JsResult<()> {
    for (key, value) in [
        ("x", x),
        ("y", y),
        ("width", width),
        ("height", height),
        ("left", x.min(x + width)),
        ("top", y.min(y + height)),
        ("right", x.max(x + width)),
        ("bottom", y.max(y + height)),
    ] {
        set(object, key, value, context)?;
    }
    Ok(())
}

pub fn make_rect(context: &mut Context, numbers: [f64; 4]) -> JsResult<JsValue> {
    let object = native_instance(context, "DOMRect", Kind::Plain, 0);
    set_rect(&object, numbers, context)?;
    Ok(object.into())
}

fn construct_rect(
    new_target: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let object = handle_instance(new_target, Kind::Plain, 0, context)?;
    let mut numbers = [0.; 4];
    for (i, slot) in numbers.iter_mut().enumerate() {
        *slot = number_arg(args, i, 0., context)?;
    }
    set_rect(&object, numbers, context)?;
    Ok(object.into())
}
