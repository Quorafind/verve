//! Installs the element classes: the interfaces, their reflected attributes and what each hands out.

use boa_engine::{
    Context, JsObject, JsResult, JsValue, js_string,
    property::{PropertyDescriptor, PropertyKey},
};
use verve::native::{self, arg_text, closure, illegal_constructor, js_text};

use super::{
    ANCHOR_ACCESSORS, ANCHOR_METHODS, ANCHOR_REFLECTED, BUTTON_ACCESSORS, BUTTON_REFLECTED,
    CELL_ACCESSORS, CELL_REFLECTED, CLASS_LIST_ACCESSORS, CLASS_LIST_METHODS, DIALOG_ACCESSORS,
    DIALOG_METHODS, ELEMENT_ACCESSORS, ELEMENT_METHODS, FIELD_ACCESSORS, FIELD_METHODS,
    FOCUS_METHODS, FORM_ACCESSORS, FORM_METHODS, FORM_REFLECTED, HTML_ELEMENT_ACCESSORS,
    HTML_ELEMENT_METHODS, HTML_REFLECTED, INPUT_ACCESSORS, INPUT_REFLECTED, LABEL_ACCESSORS,
    MEDIA_REFLECTED, OPEN_REFLECTED, OPTION_ACCESSORS, OPTION_REFLECTED, PLAIN_HTML_CLASSES,
    PROGRESS_ACCESSORS, ROW_ACCESSORS, ROW_METHODS, Reflect, SECTION_ACCESSORS, SECTION_METHODS,
    SELECT_ACCESSORS, SELECT_METHODS, SELECT_REFLECTED, STYLE_METHODS, STYLED_ACCESSORS,
    SVG_CLASSES, TABLE_ACCESSORS, TABLE_METHODS, TEXTAREA_ACCESSORS, TEXTAREA_REFLECTED, list_node,
    reflect,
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
    reflected: &[(&str, &str, Reflect)],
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
    reflect(context, &prototype, reflected)?;
    Ok(prototype)
}

pub fn install(context: &mut Context) -> JsResult<()> {
    install_element_classes(context)?;
    install_form_classes(context)?;
    install_link_classes(context)?;
    install_media_classes(context)?;
    install_table_classes(context)?;
    install_document_classes(context)?;
    install_reflected_attributes(context)?;
    install_extra_accessors(context)?;
    crate::bind::slot::install(context)?;
    install_svg_classes(context)?;
    install_handouts(context)?;
    Ok(())
}

fn install_element_classes(context: &mut Context) -> JsResult<()> {
    let element = full_class(
        context,
        "Element",
        "Node",
        ELEMENT_METHODS,
        ELEMENT_ACCESSORS,
        &[],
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
    reflect(context, &html, HTML_REFLECTED)?;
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
        INPUT_REFLECTED,
    )
    .and_then(|p| {
        extend_prototype(
            context,
            &p,
            &[
                ("stepUp", 1, |_, _, _| Ok(JsValue::undefined())),
                ("stepDown", 1, |_, _, _| Ok(JsValue::undefined())),
                ("showPicker", 0, |_, _, _| Ok(JsValue::undefined())),
            ],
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
        TEXTAREA_REFLECTED,
    )
    .and_then(|p| extend_prototype(context, &p, &[], TEXTAREA_ACCESSORS).map(|_| p))?;
    full_class(
        context,
        "HTMLSelectElement",
        "HTMLElement",
        SELECT_METHODS,
        SELECT_ACCESSORS,
        SELECT_REFLECTED,
    )?;
    full_class(
        context,
        "HTMLOptionElement",
        "HTMLElement",
        &[],
        OPTION_ACCESSORS,
        OPTION_REFLECTED,
    )?;
    full_class(
        context,
        "HTMLButtonElement",
        "HTMLElement",
        &[
            ("checkValidity", 0, |_, _, _| Ok(true.into())),
            ("reportValidity", 0, |_, _, _| Ok(true.into())),
            ("setCustomValidity", 1, |_, _, _| Ok(JsValue::undefined())),
        ],
        BUTTON_ACCESSORS,
        BUTTON_REFLECTED,
    )?;
    full_class(
        context,
        "HTMLFormElement",
        "HTMLElement",
        FORM_METHODS,
        FORM_ACCESSORS,
        FORM_REFLECTED,
    )?;
    full_class(
        context,
        "HTMLLabelElement",
        "HTMLElement",
        &[],
        LABEL_ACCESSORS,
        &[("htmlFor", "for", Reflect::Text)],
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
        ANCHOR_REFLECTED,
    )?;
    {
        let (_, area) = crate::state::class_of(context, "HTMLAreaElement").expect("made");
        extend_prototype(context, &area, ANCHOR_METHODS, ANCHOR_ACCESSORS)?;
        reflect(
            context,
            &area,
            &[
                ("alt", "alt", Reflect::Text),
                ("coords", "coords", Reflect::Text),
                ("shape", "shape", Reflect::Text),
            ],
        )?;
    }
    full_class(
        context,
        "HTMLImageElement",
        "HTMLElement",
        crate::canvas::IMAGE_METHODS,
        crate::canvas::IMAGE_ACCESSORS,
        crate::canvas::IMAGE_REFLECTED,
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
        MEDIA_REFLECTED,
    )?;
    let media = crate::state::class_prototype(context, "HTMLMediaElement");
    media.set(js_string!("defaultPlaybackRate"), 1, false, context)?;
    full_class(
        context,
        "HTMLVideoElement",
        "HTMLMediaElement",
        &[],
        &[],
        &[
            ("width", "width", Reflect::Number(0)),
            ("height", "height", Reflect::Number(0)),
        ],
    )?;
    bare_interface(context, "HTMLAudioElement", "HTMLMediaElement")?;
    full_class(
        context,
        "HTMLDialogElement",
        "HTMLElement",
        DIALOG_METHODS,
        DIALOG_ACCESSORS,
        OPEN_REFLECTED,
    )?;
    full_class(
        context,
        "HTMLDetailsElement",
        "HTMLElement",
        &[],
        &[],
        OPEN_REFLECTED,
    )?;
    full_class(
        context,
        "HTMLProgressElement",
        "HTMLElement",
        &[],
        PROGRESS_ACCESSORS,
        &[],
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
        &[],
    )?;
    full_class(
        context,
        "HTMLTableSectionElement",
        "HTMLElement",
        SECTION_METHODS,
        SECTION_ACCESSORS,
        &[],
    )?;
    full_class(
        context,
        "HTMLTableRowElement",
        "HTMLElement",
        ROW_METHODS,
        ROW_ACCESSORS,
        &[],
    )?;
    full_class(
        context,
        "HTMLTableCellElement",
        "HTMLElement",
        &[],
        CELL_ACCESSORS,
        CELL_REFLECTED,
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
        &[],
    )?;
    full_class(
        context,
        "HTMLStyleElement",
        "HTMLElement",
        &[],
        crate::bind::platform::STYLE_ELEMENT_ACCESSORS,
        &[
            ("media", "media", Reflect::Text),
            ("disabled", "disabled", Reflect::Flag),
        ],
    )?;
    full_class(
        context,
        "HTMLCanvasElement",
        "HTMLElement",
        crate::canvas::CANVAS_METHODS,
        crate::canvas::CANVAS_ACCESSORS,
        &[],
    )?;
    Ok(())
}

fn install_reflected_attributes(context: &mut Context) -> JsResult<()> {
    // The rest's own reflected attributes.
    for (name, reflected) in [
        (
            "HTMLScriptElement",
            &[
                ("src", "src", Reflect::Url),
                ("type", "type", Reflect::Text),
                ("async", "async", Reflect::Flag),
                ("defer", "defer", Reflect::Flag),
                ("noModule", "nomodule", Reflect::Flag),
                ("crossOrigin", "crossorigin", Reflect::Text),
                ("integrity", "integrity", Reflect::Text),
            ][..],
        ),
        (
            "HTMLLinkElement",
            &[
                ("href", "href", Reflect::Url),
                ("rel", "rel", Reflect::Text),
                ("media", "media", Reflect::Text),
                ("type", "type", Reflect::Text),
                ("as", "as", Reflect::Text),
                ("crossOrigin", "crossorigin", Reflect::Text),
                ("hreflang", "hreflang", Reflect::Text),
            ][..],
        ),
        (
            "HTMLMetaElement",
            &[
                ("name", "name", Reflect::Text),
                ("content", "content", Reflect::Text),
                ("httpEquiv", "http-equiv", Reflect::Text),
                ("charset", "charset", Reflect::Text),
            ][..],
        ),
        (
            "HTMLIFrameElement",
            &[
                ("src", "src", Reflect::Url),
                ("srcdoc", "srcdoc", Reflect::Text),
                ("name", "name", Reflect::Text),
                ("width", "width", Reflect::Text),
                ("height", "height", Reflect::Text),
                ("allow", "allow", Reflect::Text),
                ("loading", "loading", Reflect::Keyword("eager")),
            ][..],
        ),
        (
            "HTMLSourceElement",
            &[
                ("src", "src", Reflect::Url),
                ("type", "type", Reflect::Text),
                ("srcset", "srcset", Reflect::Text),
                ("media", "media", Reflect::Text),
            ][..],
        ),
        (
            "HTMLOptGroupElement",
            &[
                ("label", "label", Reflect::Text),
                ("disabled", "disabled", Reflect::Flag),
            ][..],
        ),
        (
            "HTMLFieldSetElement",
            &[
                ("disabled", "disabled", Reflect::Flag),
                ("name", "name", Reflect::Text),
            ][..],
        ),
        (
            "HTMLOListElement",
            &[
                ("start", "start", Reflect::Number(1)),
                ("reversed", "reversed", Reflect::Flag),
                ("type", "type", Reflect::Text),
            ][..],
        ),
        (
            "HTMLLIElement",
            &[("value", "value", Reflect::Number(0))][..],
        ),
        (
            "HTMLTableColElement",
            &[("span", "span", Reflect::Number(1))][..],
        ),
        (
            "HTMLTimeElement",
            &[("dateTime", "datetime", Reflect::Text)][..],
        ),
        ("HTMLDataElement", &[("value", "value", Reflect::Text)][..]),
        ("HTMLQuoteElement", &[("cite", "cite", Reflect::Url)][..]),
        (
            "HTMLModElement",
            &[
                ("cite", "cite", Reflect::Url),
                ("dateTime", "datetime", Reflect::Text),
            ][..],
        ),
        (
            "HTMLBaseElement",
            &[
                ("href", "href", Reflect::Url),
                ("target", "target", Reflect::Text),
            ][..],
        ),
        ("HTMLSlotElement", &[("name", "name", Reflect::Text)][..]),
        ("HTMLOutputElement", &[("name", "name", Reflect::Text)][..]),
        (
            "HTMLMeterElement",
            &[
                ("min", "min", Reflect::Text),
                ("max", "max", Reflect::Text),
                ("low", "low", Reflect::Text),
                ("high", "high", Reflect::Text),
                ("optimum", "optimum", Reflect::Text),
            ][..],
        ),
        (
            "HTMLEmbedElement",
            &[
                ("src", "src", Reflect::Url),
                ("type", "type", Reflect::Text),
                ("width", "width", Reflect::Text),
                ("height", "height", Reflect::Text),
            ][..],
        ),
        (
            "HTMLObjectElement",
            &[
                ("data", "data", Reflect::Url),
                ("type", "type", Reflect::Text),
                ("name", "name", Reflect::Text),
                ("width", "width", Reflect::Text),
                ("height", "height", Reflect::Text),
            ][..],
        ),
    ] {
        let prototype = crate::state::class_prototype(context, name);
        reflect(context, &prototype, reflected)?;
    }
    Ok(())
}

fn install_extra_accessors(context: &mut Context) -> JsResult<()> {
    for (name, accessors) in [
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
            )][..],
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
            )][..],
        ),
        (
            "HTMLIFrameElement",
            &[
                (
                    "contentWindow",
                    Some(
                        (|_, _, _| Ok(JsValue::null()))
                            as boa_engine::native_function::NativeFunctionPointer,
                    ),
                    None,
                ),
                (
                    "contentDocument",
                    Some(
                        (|_, _, _| Ok(JsValue::null()))
                            as boa_engine::native_function::NativeFunctionPointer,
                    ),
                    None,
                ),
            ][..],
        ),
        (
            "HTMLLinkElement",
            &[(
                "sheet",
                Some(
                    (|_, _, _| Ok(JsValue::null()))
                        as boa_engine::native_function::NativeFunctionPointer,
                ),
                None,
            )][..],
        ),
        ("HTMLSlotElement", &[][..]),
    ] {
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
        &[],
    )?;
    extend_prototype(context, &svg, FOCUS_METHODS, STYLED_ACCESSORS)?;
    full_class(
        context,
        "SVGGraphicsElement",
        "SVGElement",
        crate::bind::svg::SVG_GRAPHICS_METHODS,
        &[],
        &[],
    )?;
    for (_, name) in SVG_CLASSES {
        bare_interface(context, name, "SVGGraphicsElement")?;
    }
    let svg_svg = crate::state::class_prototype(context, "SVGSVGElement");
    extend_prototype(context, &svg_svg, crate::bind::svg::SVG_SVG_METHODS, &[])?;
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
                let id = list_node(this)?;
                let classes = read_dom(cx, |dom| {
                    dom.get(id).map(|n| n.classes.clone()).unwrap_or_default()
                });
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
    webidl_class(
        context,
        WebIdlClass {
            name: "CSSStyleDeclaration",
            length: 0,
            construct: illegal_constructor,
            parent: None,
            methods: STYLE_METHODS,
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;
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
