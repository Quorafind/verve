//! Installs the element classes: the interfaces, their reflected attributes (see `reflected`)
//! and what each hands out.

use boa_engine::{
    Context, JsObject, JsResult, JsValue, js_string,
    property::{PropertyDescriptor, PropertyKey},
};
use verve::native::{self, arg_text, closure, illegal_constructor, js_text};

use super::{
    ANCHOR_ACCESSORS, ANCHOR_METHODS, BUTTON_ACCESSORS, CELL_ACCESSORS, CLASS_LIST_ACCESSORS,
    CLASS_LIST_METHODS, DIALOG_ACCESSORS, DIALOG_METHODS, ELEMENT_ACCESSORS, ELEMENT_METHODS,
    FIELD_ACCESSORS, FIELD_METHODS, FOCUS_METHODS, FORM_ACCESSORS, FORM_METHODS,
    HTML_ELEMENT_ACCESSORS, HTML_ELEMENT_METHODS, INPUT_ACCESSORS, LABEL_ACCESSORS,
    OPTION_ACCESSORS, PLAIN_HTML_CLASSES, PROGRESS_ACCESSORS, ROW_ACCESSORS, ROW_METHODS,
    SECTION_ACCESSORS, SECTION_METHODS, SELECT_ACCESSORS, SELECT_METHODS, STYLE_ACCESSORS,
    STYLE_METHODS, STYLED_ACCESSORS, SVG_CLASSES, TABLE_ACCESSORS, TABLE_METHODS,
    TEXTAREA_ACCESSORS, list_tokens, sandbox_list,
};
use crate::bind::node::{
    CHILD_NODE_ACCESSORS, CHILD_NODE_METHODS, PARENT_NODE_ACCESSORS, PARENT_NODE_METHODS, read_dom,
    with_dom,
};
use crate::bind::{
    Accessor, Method, WebIdlClass, call_method, extend_prototype, node_of, webidl_class,
};

fn bare_interface(context: &mut Context, name: &'static str, parent: &str) -> JsResult<JsObject> {
    Ok(webidl_class(
        context,
        WebIdlClass {
            name,
            length: 0,
            construct: illegal_constructor,
            parent: Some(parent),
            methods: &[],
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?
    .1)
}

fn full_class(
    context: &mut Context,
    name: &'static str,
    parent: &str,
    methods: &[Method],
    accessors: &[Accessor],
) -> JsResult<JsObject> {
    let (_, prototype) = webidl_class(
        context,
        WebIdlClass {
            name,
            length: 0,
            construct: illegal_constructor,
            parent: Some(parent),
            methods,
            accessors,
            statics: &[],
            global: true,
        },
    )?;
    Ok(prototype)
}

pub fn install(context: &mut Context) -> JsResult<()> {
    install_element_classes(context)?;
    install_form_classes(context)?;
    install_link_classes(context)?;
    install_media_classes(context)?;
    install_table_classes(context)?;
    install_document_classes(context)?;
    install_extra_accessors(context)?;
    crate::bind::slot::install(context)?;
    install_svg_classes(context)?;
    install_handouts(context)?;
    super::reflected::install(context)?;
    Ok(())
}

fn install_element_classes(context: &mut Context) -> JsResult<()> {
    let element = full_class(
        context,
        "Element",
        "Node",
        ELEMENT_METHODS,
        ELEMENT_ACCESSORS,
    )?;
    extend_prototype(
        context,
        &element,
        PARENT_NODE_METHODS,
        PARENT_NODE_ACCESSORS,
    )?;
    extend_prototype(context, &element, CHILD_NODE_METHODS, CHILD_NODE_ACCESSORS)?;
    // `HTMLElement` is constructed only as the `super()` of a custom element's class.
    let (_, html) = webidl_class(
        context,
        WebIdlClass {
            name: "HTMLElement",
            length: 0,
            construct: crate::bind::custom::construct_html_element,
            parent: Some("Element"),
            methods: HTML_ELEMENT_METHODS,
            accessors: HTML_ELEMENT_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    extend_prototype(context, &html, FOCUS_METHODS, STYLED_ACCESSORS)?;
    for name in PLAIN_HTML_CLASSES {
        bare_interface(context, name, "HTMLElement")?;
    }
    Ok(())
}

fn install_form_classes(context: &mut Context) -> JsResult<()> {
    full_class(
        context,
        "HTMLInputElement",
        "HTMLElement",
        FIELD_METHODS,
        FIELD_ACCESSORS,
    )
    .and_then(|p| {
        extend_prototype(
            context,
            &p,
            &[("showPicker", 0, crate::controls::picker::show_picker)],
            INPUT_ACCESSORS,
        )
        .map(|_| p)
    })?;
    full_class(
        context,
        "HTMLTextAreaElement",
        "HTMLElement",
        FIELD_METHODS,
        FIELD_ACCESSORS,
    )
    .and_then(|p| extend_prototype(context, &p, &[], TEXTAREA_ACCESSORS).map(|_| p))?;
    full_class(
        context,
        "HTMLSelectElement",
        "HTMLElement",
        SELECT_METHODS,
        SELECT_ACCESSORS,
    )?;
    full_class(
        context,
        "HTMLOptionElement",
        "HTMLElement",
        &[],
        OPTION_ACCESSORS,
    )?;
    full_class(
        context,
        "HTMLButtonElement",
        "HTMLElement",
        &[],
        BUTTON_ACCESSORS,
    )?;
    full_class(
        context,
        "HTMLFormElement",
        "HTMLElement",
        FORM_METHODS,
        FORM_ACCESSORS,
    )?;
    full_class(
        context,
        "HTMLLabelElement",
        "HTMLElement",
        &[],
        LABEL_ACCESSORS,
    )?;
    Ok(())
}

fn install_link_classes(context: &mut Context) -> JsResult<()> {
    full_class(
        context,
        "HTMLAnchorElement",
        "HTMLElement",
        ANCHOR_METHODS,
        ANCHOR_ACCESSORS,
    )?;
    {
        let (_, area) = crate::state::class_of(context, "HTMLAreaElement").expect("made");
        extend_prototype(context, &area, ANCHOR_METHODS, ANCHOR_ACCESSORS)?;
    }
    full_class(
        context,
        "HTMLImageElement",
        "HTMLElement",
        crate::canvas::IMAGE_METHODS,
        crate::canvas::IMAGE_ACCESSORS,
    )?;
    Ok(())
}

fn install_media_classes(context: &mut Context) -> JsResult<()> {
    full_class(
        context,
        "HTMLMediaElement",
        "HTMLElement",
        crate::media::METHODS,
        crate::media::ACCESSORS,
    )?;
    let media = crate::state::class_prototype(context, "HTMLMediaElement");
    media.set(js_string!("defaultPlaybackRate"), 1, false, context)?;
    full_class(context, "HTMLVideoElement", "HTMLMediaElement", &[], &[])?;
    bare_interface(context, "HTMLAudioElement", "HTMLMediaElement")?;
    full_class(
        context,
        "HTMLDialogElement",
        "HTMLElement",
        DIALOG_METHODS,
        DIALOG_ACCESSORS,
    )?;
    full_class(context, "HTMLDetailsElement", "HTMLElement", &[], &[])?;
    full_class(
        context,
        "HTMLProgressElement",
        "HTMLElement",
        &[],
        PROGRESS_ACCESSORS,
    )?;
    Ok(())
}

fn install_table_classes(context: &mut Context) -> JsResult<()> {
    full_class(
        context,
        "HTMLTableElement",
        "HTMLElement",
        TABLE_METHODS,
        TABLE_ACCESSORS,
    )?;
    full_class(
        context,
        "HTMLTableSectionElement",
        "HTMLElement",
        SECTION_METHODS,
        SECTION_ACCESSORS,
    )?;
    full_class(
        context,
        "HTMLTableRowElement",
        "HTMLElement",
        ROW_METHODS,
        ROW_ACCESSORS,
    )?;
    full_class(
        context,
        "HTMLTableCellElement",
        "HTMLElement",
        &[],
        CELL_ACCESSORS,
    )?;
    Ok(())
}

fn install_document_classes(context: &mut Context) -> JsResult<()> {
    full_class(
        context,
        "HTMLTemplateElement",
        "HTMLElement",
        &[],
        crate::bind::template::TEMPLATE_ACCESSORS,
    )?;
    full_class(
        context,
        "HTMLStyleElement",
        "HTMLElement",
        &[],
        crate::bind::cssom::STYLE_ELEMENT_ACCESSORS,
    )?;
    full_class(
        context,
        "HTMLCanvasElement",
        "HTMLElement",
        crate::canvas::CANVAS_METHODS,
        crate::canvas::CANVAS_ACCESSORS,
    )?;
    Ok(())
}

const EXTRA_ACCESSORS: &[(&str, &[Accessor])] = &[
    (
        "HTMLTitleElement",
        &[(
            "text",
            Some(
                (|this, _, cx| {
                    let id = node_of(this)?;
                    Ok(js_text(&read_dom(cx, |dom| dom.text_content(id))))
                }) as boa_engine::native_function::NativeFunctionPointer,
            ),
            Some(
                (|this, args, cx| {
                    let id = node_of(this)?;
                    let value = arg_text(args, 0, cx)?;
                    with_dom(cx, |dom| dom.set_text(id, &value));
                    Ok(JsValue::undefined())
                }) as boa_engine::native_function::NativeFunctionPointer,
            ),
        )],
    ),
    (
        "HTMLScriptElement",
        &[(
            "text",
            Some(
                (|this, _, cx| {
                    let id = node_of(this)?;
                    Ok(js_text(&read_dom(cx, |dom| dom.text_content(id))))
                }) as boa_engine::native_function::NativeFunctionPointer,
            ),
            Some(
                (|this, args, cx| {
                    let id = node_of(this)?;
                    let value = arg_text(args, 0, cx)?;
                    with_dom(cx, |dom| dom.set_text(id, &value));
                    Ok(JsValue::undefined())
                }) as boa_engine::native_function::NativeFunctionPointer,
            ),
        )],
    ),
    (
        "HTMLIFrameElement",
        &[
            (
                "contentWindow",
                Some(crate::bind::iframe::content_window),
                None,
            ),
            (
                "contentDocument",
                Some(crate::bind::iframe::content_document),
                None,
            ),
            (
                "sandbox",
                Some(
                    (|this, _, cx| {
                        let id = node_of(this)?;
                        crate::bind::live::same_object(this, "sandbox", cx, |cx| {
                            sandbox_list(cx, id)
                        })
                    }) as boa_engine::native_function::NativeFunctionPointer,
                ),
                Some(
                    (|this, args, cx| {
                        let id = node_of(this)?;
                        let value = arg_text(args, 0, cx)?;
                        with_dom(cx, |dom| dom.set_attr(id, "sandbox", &value));
                        Ok(JsValue::undefined())
                    }) as boa_engine::native_function::NativeFunctionPointer,
                ),
            ),
        ],
    ),
    (
        "HTMLLinkElement",
        crate::bind::cssom::LINK_ELEMENT_ACCESSORS,
    ),
    ("HTMLSlotElement", &[]),
];

fn install_extra_accessors(context: &mut Context) -> JsResult<()> {
    for (name, accessors) in EXTRA_ACCESSORS {
        let prototype = crate::state::class_prototype(context, name);
        extend_prototype(context, &prototype, &[], accessors)?;
    }
    Ok(())
}

fn install_svg_classes(context: &mut Context) -> JsResult<()> {
    // SVG's classes, under one that shapes share.
    let svg = full_class(
        context,
        "SVGElement",
        "Element",
        &[],
        crate::bind::svg::SVG_ACCESSORS,
    )?;
    extend_prototype(context, &svg, FOCUS_METHODS, STYLED_ACCESSORS)?;
    full_class(
        context,
        "SVGGraphicsElement",
        "SVGElement",
        crate::bind::svg::SVG_GRAPHICS_METHODS,
        &[],
    )?;
    for (_, name) in SVG_CLASSES {
        bare_interface(context, name, "SVGGraphicsElement")?;
    }
    let svg_svg = crate::state::class_prototype(context, "SVGSVGElement");
    extend_prototype(context, &svg_svg, crate::bind::svg::SVG_SVG_METHODS, &[])?;
    let svg_a = crate::state::class_prototype(context, "SVGAElement");
    extend_prototype(context, &svg_a, &[], crate::bind::svg::SVG_A_ACCESSORS)?;
    bare_interface(context, "MathMLElement", "Element")?;
    Ok(())
}

fn install_handouts(context: &mut Context) -> JsResult<()> {
    // What an element hands out.
    webidl_class(
        context,
        WebIdlClass {
            name: "DOMTokenList",
            length: 0,
            construct: illegal_constructor,
            parent: None,
            methods: CLASS_LIST_METHODS,
            accessors: CLASS_LIST_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    {
        // Iterable, as a browser's is: `[...el.classList]`, `for (const c of el.classList)`.
        let prototype = crate::state::class_prototype(context, "DOMTokenList");
        let values = closure(
            context,
            "values",
            0,
            |this, _, _: &(), cx| {
                let classes = list_tokens(cx, this)?;
                let items: Vec<JsValue> = classes.iter().map(|c| js_text(c)).collect();
                let list = native::array(cx, items);
                call_method(&list, "values", &[], cx)
            },
            (),
        );
        for key in [
            PropertyKey::from(boa_engine::JsSymbol::iterator()),
            PropertyKey::from(js_string!("values")),
        ] {
            prototype.define_property_or_throw(
                key,
                PropertyDescriptor::builder()
                    .value(values.clone())
                    .writable(true)
                    .enumerable(false)
                    .configurable(true),
                context,
            )?;
        }
    }
    let (_, style_prototype) = webidl_class(
        context,
        WebIdlClass {
            name: "CSSStyleDeclaration",
            length: 0,
            construct: illegal_constructor,
            parent: None,
            methods: STYLE_METHODS,
            accessors: STYLE_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    super::style::install_logical_longhands(context, &style_prototype)?;
    webidl_class(
        context,
        WebIdlClass {
            name: "DOMStringMap",
            length: 0,
            construct: illegal_constructor,
            parent: None,
            methods: &[],
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;
    Ok(())
}
