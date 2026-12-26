//! The CSSOM's script objects (CSSOM § 6): `CSSStyleSheet`, its `CSSRuleList`, each kind of
//! `CSSRule`, `MediaList`; `document.styleSheets`, a `<style>`'s `sheet`, `new CSSStyleSheet()`
//! and `adoptedStyleSheets`. What they stand for is kept in [`crate::cssom::Cssom`], by number;
//! each number has one object, made the first time it is asked for, so `sheet.cssRules[0]` is
//! the same object each time and wherever its list changes around it.

use boa_engine::object::WeakJsObject;
use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, js_string, property::PropertyDescriptor,
};
use verve::native::{
    self, arg, arg_text, function, hidden, illegal_constructor, js_text, type_error,
};

use super::{
    Accessor, Kind, Method, WebIdlClass, dom_error, handle_of, native_instance, webidl_class,
};
use crate::cssom::{Body, Cssom, Id, Refusal};
use crate::state::shared;

mod adopted;
mod feature_values;
mod lists;
mod rules;
mod sheets;
pub use adopted::{adopted_sheets, set_adopted_sheets};
use feature_values::{FEATURE_MAP_ACCESSORS, FEATURE_MAP_METHODS, FEATURE_VALUES_ACCESSORS};
use lists::{
    MEDIA_LIST_ACCESSORS, MEDIA_LIST_METHODS, RULE_LIST_ACCESSORS, RULE_LIST_METHODS,
    media_to_string,
};
use rules::{
    CONDITION_ACCESSORS, CONTAINER_RULE_ACCESSORS, COUNTER_STYLE_ACCESSORS, DECLARATIONS_ACCESSORS,
    GROUPING_ACCESSORS, GROUPING_METHODS, IMPORT_RULE_ACCESSORS, KEYFRAME_ACCESSORS,
    KEYFRAMES_ACCESSORS, KEYFRAMES_METHODS, LAYER_BLOCK_ACCESSORS, LAYER_STATEMENT_ACCESSORS,
    MEDIA_RULE_ACCESSORS, NAMESPACE_RULE_ACCESSORS, PAGE_RULE_ACCESSORS, PALETTE_RULE_ACCESSORS,
    PROPERTY_RULE_ACCESSORS, RULE_ACCESSORS, SCOPE_RULE_ACCESSORS, STYLE_RULE_ACCESSORS,
    rule_constants,
};
pub use sheets::{LINK_ELEMENT_ACCESSORS, STYLE_ELEMENT_ACCESSORS, style_sheets};
use sheets::{
    SHEET_ACCESSORS, SHEET_METHODS, STYLE_SHEET_ACCESSORS, STYLE_SHEET_LIST_ACCESSORS,
    STYLE_SHEET_LIST_METHODS, construct_sheet,
};

/// Which of a number's objects: the sheet or rule itself, its rule list, its declarations, its
/// media list.
const OBJECT: u8 = 0;
const RULES: u8 = 1;
const STYLE: u8 = 2;
const MEDIA: u8 = 3;

fn with_cssom<R>(context: &Context, f: impl FnOnce(&mut Cssom) -> R) -> R {
    let state = shared(context);
    let mut state = state.borrow_mut();
    f(&mut state.cssom)
}

/// A change the cascade sees: the page is drawn again.
fn changed(context: &Context) {
    shared(context).borrow_mut().touch();
}

fn cached(context: &Context, facet: u8, id: Id) -> Option<JsObject> {
    shared(context)
        .borrow()
        .cssom_objects
        .get(&(facet, id))
        .and_then(WeakJsObject::upgrade)
}

fn remember(context: &Context, facet: u8, id: Id, object: &JsObject) {
    shared(context)
        .borrow_mut()
        .cssom_objects
        .insert((facet, id), object.downgrade());
}

fn refusal(context: &mut Context, refusal: Refusal, what: &str) -> boa_engine::JsError {
    dom_error(
        context,
        &format!("Failed to execute '{what}': the rule could not be changed so."),
        refusal.name(),
    )
}

/// Puts `values` on `object` as its indexed properties, read-only as a legacy platform
/// object's are, and takes away those past them.
fn sync_indexed(object: &JsObject, values: Vec<JsValue>, context: &mut Context) -> JsResult<()> {
    let count = values.len();
    for (index, value) in values.into_iter().enumerate() {
        object.define_property_or_throw(
            index as u32,
            PropertyDescriptor::builder()
                .value(value)
                .writable(false)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    let mut index = count as u32;
    while object.has_own_property(index, context)? {
        object.delete_property_or_throw(index, context)?;
        index += 1;
    }
    Ok(())
}

/// The rules of `container` as their objects.
fn rule_objects(context: &mut Context, container: Id) -> Vec<JsValue> {
    let ids = with_cssom(context, |c| {
        c.children(container).cloned().unwrap_or_default()
    });
    ids.into_iter().map(|id| rule_object(context, id)).collect()
}

/// Brings the indexed properties of `container`'s rule list (and of a `@keyframes` itself) in
/// line with its rules.
fn sync_rules(context: &mut Context, container: Id) -> JsResult<()> {
    let list = cached(context, RULES, container);
    let keyframes = with_cssom(context, |c| {
        matches!(
            c.rule(container).map(|r| &r.body),
            Some(Body::Keyframes { .. })
        )
    })
    .then(|| cached(context, OBJECT, container))
    .flatten();
    if list.is_none() && keyframes.is_none() {
        return Ok(());
    }
    let values = rule_objects(context, container);
    if let Some(list) = list {
        sync_indexed(&list, values.clone(), context)?;
    }
    if let Some(keyframes) = keyframes {
        sync_indexed(&keyframes, values, context)?;
    }
    Ok(())
}

fn sync_media(context: &mut Context, owner: Id) -> JsResult<()> {
    let Some(list) = cached(context, MEDIA, owner) else {
        return Ok(());
    };
    let values = with_cssom(context, |c| c.media(owner).cloned().unwrap_or_default())
        .iter()
        .map(|medium| js_text(medium))
        .collect();
    sync_indexed(&list, values, context)
}

/// The object of rule `id`: one per rule.
pub(crate) fn rule_object(context: &mut Context, id: Id) -> JsValue {
    if let Some(object) = cached(context, OBJECT, id) {
        return object.into();
    }
    let Some(class) = with_cssom(context, |c| c.rule(id).map(|r| r.body.class())) else {
        return JsValue::null();
    };
    let object = native_instance(context, class, Kind::Rule, id);
    remember(context, OBJECT, id, &object);
    if class == "CSSKeyframesRule" {
        let _ = sync_rules(context, id);
    }
    object.into()
}

/// The object of sheet `id`: one per sheet.
fn sheet_object(context: &mut Context, id: Id) -> JsValue {
    if let Some(object) = cached(context, OBJECT, id) {
        return object.into();
    }
    let object = native_instance(context, "CSSStyleSheet", Kind::Sheet, id);
    remember(context, OBJECT, id, &object);
    object.into()
}

/// `cssRules` of a sheet or a rule: one list each, kept in step with its rules.
fn rule_list(context: &mut Context, container: Id) -> JsResult<JsValue> {
    let clean = with_cssom(context, |c| {
        c.sheet_of(container)
            .is_none_or(|sheet| c.sheet_origin_clean(sheet))
    });
    if !clean {
        return Err(dom_error(
            context,
            "The stylesheet is not origin-clean.",
            "SecurityError",
        ));
    }
    if let Some(object) = cached(context, RULES, container) {
        return Ok(object.into());
    }
    let object = native_instance(context, "CSSRuleList", Kind::RuleList, container);
    remember(context, RULES, container, &object);
    sync_rules(context, container)?;
    Ok(object.into())
}

fn media_list(context: &mut Context, owner: Id) -> JsResult<JsValue> {
    if let Some(object) = cached(context, MEDIA, owner) {
        return Ok(object.into());
    }
    let object = native_instance(context, "MediaList", Kind::MediaList, owner);
    remember(context, MEDIA, owner, &object);
    sync_media(context, owner)?;
    Ok(object.into())
}

/// A rule's `style`: one declaration object per rule.
fn rule_style(context: &mut Context, id: Id) -> JsResult<JsValue> {
    if let Some(object) = cached(context, STYLE, id) {
        return Ok(object.into());
    }
    let page = with_cssom(context, |c| {
        matches!(c.rule(id).map(|r| &r.body), Some(Body::Page { .. }))
    });
    let class = if page {
        "CSSPageDescriptors"
    } else {
        "CSSStyleDeclaration"
    };
    let proxy = super::element::declaration_proxy(context, class, Kind::RuleStyle, id)?;
    if let Some(object) = proxy.as_object() {
        remember(context, STYLE, id, &object);
    }
    Ok(proxy)
}

fn rule_of(this: &JsValue) -> JsResult<Id> {
    handle_of(this, Kind::Rule).ok_or_else(|| type_error("Illegal invocation: not a CSSRule"))
}

fn sheet_of(this: &JsValue) -> JsResult<Id> {
    handle_of(this, Kind::Sheet)
        .ok_or_else(|| type_error("Illegal invocation: not a CSSStyleSheet"))
}

/// The body of rule `this`, read with `f`.
fn read_rule<R>(this: &JsValue, context: &Context, f: impl FnOnce(&Body) -> R) -> JsResult<R> {
    let id = rule_of(this)?;
    with_cssom(context, |c| c.rule(id).map(|r| f(&r.body)))
        .ok_or_else(|| type_error("Illegal invocation: not a CSSRule"))
}

fn text_or_null(text: Option<&str>) -> JsValue {
    text.map_or(JsValue::null(), js_text)
}

/// An `unsigned long` argument, as WebIDL converts it (`-1` is 4294967295).
fn unsigned(args: &[JsValue], index: usize, default: u32, context: &mut Context) -> JsResult<u32> {
    let value = arg(args, index);
    if value.is_undefined() {
        return Ok(default);
    }
    value.to_u32(context)
}

/// `insertRule(rule, index)` of a sheet or a grouping rule.
fn insert_into(
    container: Id,
    args: &[JsValue],
    what: &str,
    context: &mut Context,
) -> JsResult<JsValue> {
    if args.is_empty() {
        return Err(type_error(format!(
            "Failed to execute '{what}': 1 argument required, but only 0 present."
        )));
    }
    let text = arg_text(args, 0, context)?;
    let index = unsigned(args, 1, 0, context)? as usize;
    let placed = with_cssom(context, |c| c.insert_rule(container, &text, index));
    let placed = placed.map_err(|r| refusal(context, r, what))?;
    sync_rules(context, container)?;
    changed(context);
    Ok((placed as u32).into())
}

/// `deleteRule(index)` of a sheet or a grouping rule.
fn delete_from(
    container: Id,
    args: &[JsValue],
    what: &str,
    context: &mut Context,
) -> JsResult<JsValue> {
    if args.is_empty() {
        return Err(type_error(format!(
            "Failed to execute '{what}': 1 argument required, but only 0 present."
        )));
    }
    let index = unsigned(args, 0, 0, context)? as usize;
    with_cssom(context, |c| c.delete_rule(container, index))
        .map_err(|r| refusal(context, r, what))?;
    sync_rules(context, container)?;
    changed(context);
    Ok(JsValue::undefined())
}

/// Refuses a change to a sheet whose `replace()` is pending.
fn modifiable(sheet: Id, context: &mut Context) -> JsResult<()> {
    if !with_cssom(context, |c| c.sheet_origin_clean(sheet)) {
        return Err(dom_error(
            context,
            "The stylesheet is not origin-clean.",
            "SecurityError",
        ));
    }
    if with_cssom(context, |c| c.sheet(sheet).is_some_and(|s| s.replacing)) {
        return Err(dom_error(
            context,
            "The style sheet cannot be modified while replace() is pending.",
            "NotAllowedError",
        ));
    }
    Ok(())
}

fn cssom_interface(
    context: &mut Context,
    name: &'static str,
    parent: Option<&str>,
    methods: &[Method],
    accessors: &[Accessor],
) -> JsResult<(JsObject, JsObject)> {
    webidl_class(
        context,
        WebIdlClass {
            name,
            length: 0,
            construct: illegal_constructor,
            parent,
            methods,
            accessors,
            statics: &[],
            global: true,
        },
    )
}

/// What `@page` declares, each an accessor of `CSSPageDescriptors` by its CSS name and its
/// camel-case one.
const PAGE_DESCRIPTORS: &[(&str, &str)] = &[
    ("margin", "margin"),
    ("margin-top", "marginTop"),
    ("margin-right", "marginRight"),
    ("margin-bottom", "marginBottom"),
    ("margin-left", "marginLeft"),
    ("size", "size"),
    ("page-orientation", "pageOrientation"),
    ("marks", "marks"),
    ("bleed", "bleed"),
];

/// `@page`'s declaration block: a `CSSStyleDeclaration` whose prototype names each page
/// descriptor.
fn install_page_descriptors(context: &mut Context) -> JsResult<()> {
    let (_, prototype) = cssom_interface(
        context,
        "CSSPageDescriptors",
        Some("CSSStyleDeclaration"),
        &[],
        &[],
    )?;
    fn call(this: &JsValue, method: &str, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
        let object = this
            .as_object()
            .ok_or_else(|| type_error("Illegal invocation: not a CSSPageDescriptors"))?;
        let function = object.get(JsString::from(method), cx)?;
        match function.as_callable() {
            Some(function) => function.call(this, args, cx),
            None => Err(type_error("Illegal invocation: not a CSSPageDescriptors")),
        }
    }
    for (css, camel) in PAGE_DESCRIPTORS {
        let getter = native::closure(
            context,
            css,
            0,
            |this, _, name: &JsString, cx| {
                call(this, "getPropertyValue", &[name.clone().into()], cx)
            },
            JsString::from(*css),
        );
        let setter = native::closure(
            context,
            css,
            1,
            |this, args, name: &JsString, cx| {
                call(
                    this,
                    "setProperty",
                    &[name.clone().into(), arg(args, 0)],
                    cx,
                )?;
                Ok(JsValue::undefined())
            },
            JsString::from(*css),
        );
        for key in [*css, *camel] {
            prototype.define_property_or_throw(
                JsString::from(key),
                PropertyDescriptor::builder()
                    .get(getter.clone())
                    .set(setter.clone())
                    .enumerable(true)
                    .configurable(true),
                context,
            )?;
        }
    }
    Ok(())
}

/// Makes the CSSOM's interfaces.
#[allow(clippy::too_many_lines)]
pub(super) fn install(context: &mut Context) -> JsResult<()> {
    install_page_descriptors(context)?;
    cssom_interface(context, "StyleSheet", None, &[], STYLE_SHEET_ACCESSORS)?;
    webidl_class(
        context,
        WebIdlClass {
            name: "CSSStyleSheet",
            length: 0,
            construct: construct_sheet,
            parent: Some("StyleSheet"),
            methods: SHEET_METHODS,
            accessors: SHEET_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    cssom_interface(
        context,
        "StyleSheetList",
        None,
        STYLE_SHEET_LIST_METHODS,
        STYLE_SHEET_LIST_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSRuleList",
        None,
        RULE_LIST_METHODS,
        RULE_LIST_ACCESSORS,
    )?;
    let (_, media_prototype) = cssom_interface(
        context,
        "MediaList",
        None,
        MEDIA_LIST_METHODS,
        MEDIA_LIST_ACCESSORS,
    )?;
    // Lists with an indexed getter and a length iterate as arrays do (`[...sheet.cssRules]`).
    let values = native::global(context, "Array")?
        .to_object(context)?
        .get(js_string!("prototype"), context)?
        .to_object(context)?
        .get(js_string!("values"), context)?;
    for name in [
        "StyleSheetList",
        "CSSRuleList",
        "MediaList",
        "CSSStyleDeclaration",
    ] {
        let prototype = crate::state::class_prototype(context, name);
        prototype.define_property_or_throw(
            boa_engine::JsSymbol::iterator(),
            PropertyDescriptor::builder()
                .value(values.clone())
                .writable(true)
                .enumerable(false)
                .configurable(true),
            context,
        )?;
    }
    // `toString` is the stringifier: not listed among the interface's own members.
    let to_string = function(context, "toString", 0, media_to_string);
    hidden(&media_prototype, js_string!("toString"), to_string, context)?;
    let (rule, rule_prototype) = cssom_interface(context, "CSSRule", None, &[], RULE_ACCESSORS)?;
    rule_constants(&rule, &rule_prototype, context)?;
    cssom_interface(
        context,
        "CSSGroupingRule",
        Some("CSSRule"),
        GROUPING_METHODS,
        GROUPING_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSConditionRule",
        Some("CSSGroupingRule"),
        &[],
        CONDITION_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSStyleRule",
        Some("CSSGroupingRule"),
        &[],
        STYLE_RULE_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSMediaRule",
        Some("CSSConditionRule"),
        &[],
        MEDIA_RULE_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSSupportsRule",
        Some("CSSConditionRule"),
        &[],
        &[],
    )?;
    cssom_interface(
        context,
        "CSSContainerRule",
        Some("CSSConditionRule"),
        &[],
        CONTAINER_RULE_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSLayerBlockRule",
        Some("CSSGroupingRule"),
        &[],
        LAYER_BLOCK_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSLayerStatementRule",
        Some("CSSRule"),
        &[],
        LAYER_STATEMENT_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSScopeRule",
        Some("CSSGroupingRule"),
        &[],
        SCOPE_RULE_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSStartingStyleRule",
        Some("CSSGroupingRule"),
        &[],
        &[],
    )?;
    cssom_interface(
        context,
        "CSSPageRule",
        Some("CSSGroupingRule"),
        &[],
        PAGE_RULE_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSImportRule",
        Some("CSSRule"),
        &[],
        IMPORT_RULE_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSNamespaceRule",
        Some("CSSRule"),
        &[],
        NAMESPACE_RULE_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSFontFaceRule",
        Some("CSSRule"),
        &[],
        DECLARATIONS_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSKeyframesRule",
        Some("CSSRule"),
        KEYFRAMES_METHODS,
        KEYFRAMES_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSKeyframeRule",
        Some("CSSRule"),
        &[],
        KEYFRAME_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSCounterStyleRule",
        Some("CSSRule"),
        &[],
        COUNTER_STYLE_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSPropertyRule",
        Some("CSSRule"),
        &[],
        PROPERTY_RULE_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSFontFeatureValuesRule",
        Some("CSSRule"),
        &[],
        FEATURE_VALUES_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSFontFeatureValuesMap",
        None,
        FEATURE_MAP_METHODS,
        FEATURE_MAP_ACCESSORS,
    )?;
    {
        let prototype = crate::state::class_prototype(context, "CSSFontFeatureValuesMap");
        let entries = prototype.get(js_string!("entries"), context)?;
        prototype.define_property_or_throw(
            boa_engine::JsSymbol::iterator(),
            PropertyDescriptor::builder()
                .value(entries)
                .writable(true)
                .enumerable(false)
                .configurable(true),
            context,
        )?;
    }
    cssom_interface(
        context,
        "CSSFontPaletteValuesRule",
        Some("CSSRule"),
        &[],
        PALETTE_RULE_ACCESSORS,
    )?;
    cssom_interface(
        context,
        "CSSNestedDeclarations",
        Some("CSSRule"),
        &[],
        DECLARATIONS_ACCESSORS,
    )?;
    Ok(())
}
