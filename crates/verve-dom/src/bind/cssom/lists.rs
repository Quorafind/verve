//! `CSSRuleList` and `MediaList`.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{arg, arg_text, js_text, type_error};

use super::{changed, rule_object, sync_media, text_or_null, unsigned, with_cssom};
use crate::bind::{Accessor, Kind, Method, dom_error, handle_of};
use crate::cssom::{Id, media_text, parse_media_list, parse_medium};

fn list_container(this: &JsValue) -> JsResult<Id> {
    handle_of(this, Kind::RuleList)
        .ok_or_else(|| type_error("Illegal invocation: not a CSSRuleList"))
}

pub(super) const RULE_LIST_ACCESSORS: &[Accessor] = &[(
    "length",
    Some(|this, _, cx| {
        let container = list_container(this)?;
        Ok((with_cssom(cx, |c| c.children(container).map_or(0, Vec::len)) as u32).into())
    }),
    None,
)];

pub(super) const RULE_LIST_METHODS: &[Method] = &[("item", 1, |this, args, cx| {
    let container = list_container(this)?;
    let index = unsigned(args, 0, 0, cx)? as usize;
    let id = with_cssom(cx, |c| {
        c.children(container).and_then(|r| r.get(index).copied())
    });
    Ok(id.map_or(JsValue::null(), |id| rule_object(cx, id)))
})];

/// A `TypeError` when a required argument is missing.
fn required(args: &[JsValue], what: &str, class: &str) -> JsResult<()> {
    if args.is_empty() {
        return Err(type_error(format!(
            "Failed to execute '{what}' on '{class}': 1 argument required, but only 0 present."
        )));
    }
    Ok(())
}

fn media_owner(this: &JsValue) -> JsResult<Id> {
    handle_of(this, Kind::MediaList)
        .ok_or_else(|| type_error("Illegal invocation: not a MediaList"))
}

pub(super) fn set_media_text(owner: Id, text: &str, context: &mut Context) -> JsResult<JsValue> {
    let media = parse_media_list(text);
    with_cssom(context, |c| c.change_media(owner, |list| *list = media));
    sync_media(context, owner)?;
    changed(context);
    Ok(JsValue::undefined())
}

fn media_text_of(owner: Id, context: &Context) -> String {
    with_cssom(context, |c| {
        c.media(owner).map(|m| media_text(m)).unwrap_or_default()
    })
}

pub(super) const MEDIA_LIST_ACCESSORS: &[Accessor] = &[
    (
        "mediaText",
        Some(|this, _, cx| Ok(js_text(&media_text_of(media_owner(this)?, cx)))),
        Some(|this, args, cx| {
            let owner = media_owner(this)?;
            let value = arg(args, 0);
            let text = if value.is_null() {
                String::new()
            } else {
                value.to_string(cx)?.to_std_string_escaped()
            };
            set_media_text(owner, &text, cx)
        }),
    ),
    (
        "length",
        Some(|this, _, cx| {
            let owner = media_owner(this)?;
            Ok((with_cssom(cx, |c| c.media(owner).map_or(0, Vec::len)) as u32).into())
        }),
        None,
    ),
];

pub(super) const MEDIA_LIST_METHODS: &[Method] = &[
    ("item", 1, |this, args, cx| {
        let owner = media_owner(this)?;
        let index = unsigned(args, 0, 0, cx)? as usize;
        let medium = with_cssom(cx, |c| c.media(owner).and_then(|m| m.get(index).cloned()));
        Ok(text_or_null(medium.as_deref()))
    }),
    ("appendMedium", 1, |this, args, cx| {
        let owner = media_owner(this)?;
        required(args, "appendMedium", "MediaList")?;
        let text = arg_text(args, 0, cx)?;
        let medium = parse_medium(&text).unwrap_or_else(|| "not all".to_owned());
        with_cssom(cx, |c| {
            c.change_media(owner, |list| {
                if !list.contains(&medium) {
                    list.push(medium);
                }
            })
        });
        sync_media(cx, owner)?;
        changed(cx);
        Ok(JsValue::undefined())
    }),
    ("deleteMedium", 1, |this, args, cx| {
        let owner = media_owner(this)?;
        required(args, "deleteMedium", "MediaList")?;
        let text = arg_text(args, 0, cx)?;
        let medium = parse_medium(&text).unwrap_or_else(|| "not all".to_owned());
        let present = with_cssom(cx, |c| c.media(owner).is_some_and(|m| m.contains(&medium)));
        if !present {
            return Err(dom_error(
                cx,
                "Failed to execute 'deleteMedium' on 'MediaList': Failed to delete the medium.",
                "NotFoundError",
            ));
        }
        with_cssom(cx, |c| {
            c.change_media(owner, |list| list.retain(|m| *m != medium))
        });
        sync_media(cx, owner)?;
        changed(cx);
        Ok(JsValue::undefined())
    }),
];

/// `MediaList`'s stringifier: its `mediaText`.
pub(super) fn media_to_string(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    Ok(js_text(&media_text_of(media_owner(this)?, context)))
}
