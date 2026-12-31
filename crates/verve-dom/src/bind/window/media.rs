//! Live media queries and change notifications for `window.matchMedia`.

use boa_engine::{Context, JsObject, JsResult, JsValue, js_string, property::PropertyDescriptor};
use verve::native::{arg, arg_text, get, illegal_constructor, js_text, text_of};

use crate::bind::{Accessor, Method, WebIdlClass, call_method, events, webidl_class};
use crate::css::MediaQuery;
use crate::state::shared;

fn media_of(this: &JsValue, context: &mut Context) -> JsResult<String> {
    text_of(&get(this, "media", context)?, context)
}

const MEDIA_QUERY_ACCESSORS: &[Accessor] = &[(
    "matches",
    Some(|this, _, cx| {
        let media = media_of(this, cx)?;
        let env = shared(cx).borrow().env.clone();
        Ok(MediaQuery::new(&media).matches(&env).into())
    }),
    None,
)];

const MEDIA_QUERY_METHODS: &[Method] = &[
    ("addListener", 1, |this, args, cx| {
        let callback = arg(args, 0);
        if callback.is_callable() {
            call_method(this, "addEventListener", &[js_text("change"), callback], cx)?;
        }
        Ok(JsValue::undefined())
    }),
    ("removeListener", 1, |this, args, cx| {
        call_method(
            this,
            "removeEventListener",
            &[js_text("change"), arg(args, 0)],
            cx,
        )
    }),
];

/// `matchMedia(query)`: a list whose `matches` follows the viewport and colour scheme, and
/// which hears `change` when they move it.
pub(super) fn match_media(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let query = arg_text(args, 0, context)?;
    let (target, list) = {
        let class = |name| crate::state::class_of(context, name).expect("made").0;
        (class("EventTarget"), class("MediaQueryList"))
    };
    let object = target.construct(&[], Some(&list), context)?;
    object.define_property_or_throw(
        js_string!("media"),
        PropertyDescriptor::builder()
            .value(js_text(&query))
            .writable(false)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    let env = shared(context).borrow().env.clone();
    let media = MediaQuery::new(&query);
    let matches = media.matches(&env);
    shared(context)
        .borrow_mut()
        .media_lists
        .push((object.downgrade(), media, matches));
    Ok(object.into())
}

/// The lists whose answer the environment changed hear `change`.
pub fn media_changed(context: &mut Context) -> JsResult<()> {
    let changed: Vec<(JsObject, String, bool)> = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let env = state.env.clone();
        state.media_lists.retain(|(weak, ..)| weak.is_alive());
        state
            .media_lists
            .iter_mut()
            .filter_map(|(weak, media, last)| {
                let now = media.matches(&env);
                if now == *last {
                    return None;
                }
                *last = now;
                weak.upgrade().map(|o| (o, media.text().to_owned(), now))
            })
            .collect()
    };
    for (list, media, matches) in changed {
        events::fire(
            context,
            &list.into(),
            "MediaQueryListEvent",
            "change",
            &[
                ("media", js_text(&media)),
                ("matches", matches.into()),
                ("bubbles", false.into()),
                ("cancelable", false.into()),
            ],
        )?;
    }
    Ok(())
}

pub(super) fn install(context: &mut Context) -> JsResult<()> {
    webidl_class(
        context,
        WebIdlClass {
            name: "MediaQueryList",
            length: 0,
            construct: illegal_constructor,
            parent: Some("EventTarget"),
            methods: MEDIA_QUERY_METHODS,
            accessors: MEDIA_QUERY_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    let media_proto = crate::state::class_prototype(context, "MediaQueryList");
    verve::dom_events::handler_accessors(context, &media_proto, &["change"])?;
    Ok(())
}
