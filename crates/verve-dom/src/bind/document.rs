//! `Document` — the window's, and the ones `DOMParser` and `document.implementation` make —
//! with `DOMParser`, `XMLSerializer` and `DOMImplementation`.

use boa_engine::{Context, JsResult, JsValue, js_string};
use verve::native::{
    self, arg, arg_text, function, hidden, illegal_constructor, js_text, text_of, type_error,
};

use super::node::{PARENT_NODE_ACCESSORS, PARENT_NODE_METHODS, read_dom, with_dom, wrap, wrap_opt};
use super::{
    Accessor, Kind, Method, WebIdlClass, dom_error, extend_prototype, handle_instance,
    native_instance, node_id, node_of, opt_string, webidl_class,
};
use crate::dom::{Dom, Namespace, NodeId, NodeKind};
use crate::state::shared;

/// The embedder's cookie jar, if the page has one: `document.cookie` goes to it.
fn jar_of(
    context: &mut Context,
    doc: NodeId,
) -> JsResult<Option<std::rc::Rc<dyn crate::CookieBackend>>> {
    // 沙箱中的页面仍有真实 URL，但缺少 allow-same-origin 时只能使用不透明源。
    if shared(context).borrow().sandboxed(doc, "allow-same-origin") {
        return Err(dom_error(
            context,
            "The document is sandboxed.",
            "SecurityError",
        ));
    }
    Ok(shared(context).borrow().cookies.clone())
}

/// The document a document's member is asked of: a parsed one, or the window's.
fn document_of(this: &JsValue, context: &Context) -> NodeId {
    read_dom(context, |dom| {
        node_id(this)
            .filter(|id| matches!(dom.get(*id).map(|n| &n.kind), Some(NodeKind::Document)))
            .unwrap_or(dom.document)
    })
}

/// Formats a `Document.prototype.lastModified` string (`MM/DD/YYYY hh:mm:ss` in local time),
/// using `ms` when the document has an HTTP `Last-Modified` header or current time otherwise.
fn format_last_modified(ms: Option<f64>, cx: &mut Context) -> JsResult<JsValue> {
    let date = boa_engine::object::builtins::JsDate::new(cx);
    if let Some(ms) = ms {
        date.set_time(ms, cx)?;
    }
    let month = date.get_month(cx)?.to_i32(cx)? + 1;
    let day = date.get_date(cx)?.to_i32(cx)?;
    let year = date.get_full_year(cx)?.to_i32(cx)?;
    let hours = date.get_hours(cx)?.to_i32(cx)?;
    let minutes = date.get_minutes(cx)?.to_i32(cx)?;
    let seconds = date.get_seconds(cx)?.to_i32(cx)?;
    Ok(js_text(&format!(
        "{month:02}/{day:02}/{year:04} {hours:02}:{minutes:02}:{seconds:02}"
    )))
}

/// `Document.prototype.URL` and `documentURI`: the address of the document, a frame's its own.
fn document_url(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let doc = node_of(this)?;
    Ok(js_text(shared(context).borrow().document_url(doc).as_str()))
}

/// `characterSet`, `charset` and `inputEncoding`: the encoding the document was read in.
fn character_set(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let doc = document_of(this, context);
    Ok(js_text(read_dom(context, |dom| {
        dom.document_encoding(doc).name()
    })))
}

/// `document.open()` of a document that is not the window's: what it held is taken out, and
/// a parser of its own reads what is written to it from now on.
fn open_document(context: &mut Context, doc: NodeId) {
    with_dom(context, |dom| {
        dom.empty(doc);
        dom.fill_html_document(doc);
    });
    let parser = read_dom(context, |dom| crate::html::StreamParser::new(dom, doc));
    shared(context)
        .borrow_mut()
        .open_documents
        .insert(doc, parser);
}

/// `markup` written to `doc`, when it is open: read as far as it goes. Answers whether it was.
fn write_open(context: &mut Context, doc: NodeId, markup: &str) -> bool {
    let parser = shared(context).borrow_mut().open_documents.remove(&doc);
    let Some(mut parser) = parser else {
        return false;
    };
    parser.feed(markup);
    with_dom(context, |dom| read_written(&mut parser, dom));
    shared(context)
        .borrow_mut()
        .open_documents
        .insert(doc, parser);
    true
}

/// Reads on as far as what was written goes. The scripts in it do not run: the document has
/// no window of its own to run them in.
fn read_written(parser: &mut crate::html::StreamParser, dom: &mut Dom) {
    while let crate::html::Step::Script(_) = parser.step(dom) {}
}

/// The document's `html` element: its document element, when that is an HTML `<html>`.
fn html_element(dom: &Dom, doc: NodeId) -> Option<NodeId> {
    dom.document_element(doc).filter(|html| {
        dom.get(*html)
            .is_some_and(|n| n.namespace == Namespace::Html && n.tag() == Some("html"))
    })
}

/// Whether `id` is an HTML `<body>` or `<frameset>`.
fn is_body_or_frameset(dom: &Dom, id: NodeId) -> bool {
    dom.get(id).is_some_and(|n| {
        n.namespace == Namespace::Html && matches!(n.tag(), Some("body" | "frameset"))
    })
}

/// The document's body element: the first `<body>` or `<frameset>` child of its `html` element.
fn body_element(dom: &Dom, doc: NodeId) -> Option<NodeId> {
    let html = html_element(dom, doc)?;
    (dom.children(html).iter().copied()).find(|c| is_body_or_frameset(dom, *c))
}

/// The document's body element when it is a `<body>` (not a `<frameset>`): what the obsolete
/// colour attributes of the document read and write.
fn body_for_colors(dom: &Dom, doc: NodeId) -> Option<NodeId> {
    body_element(dom, doc).filter(|body| dom.get(*body).and_then(|n| n.tag()) == Some("body"))
}

/// `document.fgColor` and its kin: the body's `name` attribute, `""` without one.
fn body_color(this: &JsValue, cx: &mut Context, name: &str) -> JsResult<JsValue> {
    let doc = document_of(this, cx);
    let value = read_dom(cx, |dom| {
        body_for_colors(dom, doc).and_then(|body| dom.get_attr(body, name))
    });
    Ok(js_text(value.as_deref().unwrap_or("")))
}

/// Sets the body's `name` attribute (`null` as `""`); nothing without a `<body>`.
fn set_body_color(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
    name: &str,
) -> JsResult<JsValue> {
    let doc = document_of(this, cx);
    let value = if args.first().is_some_and(JsValue::is_null) {
        String::new()
    } else {
        arg_text(args, 0, cx)?
    };
    with_dom(cx, |dom| {
        if let Some(body) = body_for_colors(dom, doc) {
            dom.set_attr(body, name, &value);
        }
    });
    Ok(JsValue::undefined())
}

fn child_tagged(dom: &Dom, doc: NodeId, tag: &str) -> Option<NodeId> {
    let html = dom.document_element(doc)?;
    dom.children(html)
        .iter()
        .copied()
        .find(|c| dom.get(*c).and_then(|n| n.tag()) == Some(tag))
}

/// Makes a node with `make` for the document `this`: that document is its node document.
fn create_in(
    this: &JsValue,
    context: &mut Context,
    make: impl FnOnce(&mut Dom) -> NodeId,
) -> JsValue {
    let doc = document_of(this, context);
    let id = with_dom(context, |dom| {
        let id = make(dom);
        dom.set_owner(id, doc);
        id
    });
    wrap(context, id)
}

/// The element `createElement` makes for the document `this`: one of a custom element's class
/// when its tag was defined.
pub fn create_element(
    this: &JsValue,
    context: &mut Context,
    tag: &str,
    namespace: Namespace,
) -> JsResult<JsValue> {
    if tag.is_empty()
        || !tag
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_' || c == ':')
        || tag.contains(|c: char| c.is_whitespace() || c == '<' || c == '>')
    {
        return Err(dom_error(
            context,
            &format!(
                "Failed to execute 'createElement' on 'Document': The tag name provided ('{tag}') is not a valid name."
            ),
            "InvalidCharacterError",
        ));
    }
    if namespace == Namespace::Html
        && let Some(class) = super::custom::class_of(context, &tag.to_ascii_lowercase())
    {
        return super::custom::create(context, &class);
    }
    Ok(create_in(this, context, |dom| {
        dom.create_element_ns(tag, namespace)
    }))
}

/// A qualified name's prefix, if it has one, and its local name.
fn split_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once(':') {
        Some((prefix, local)) => (Some(prefix), local),
        None => (None, name),
    }
}

/// The DOM's "valid namespace prefix": not empty, with no ASCII whitespace, NUL, `/` or `>`.
fn valid_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && !prefix.contains(|c: char| c.is_ascii_whitespace() || matches!(c, '\0' | '/' | '>'))
}

/// The DOM's "valid element local name": one that starts with an ASCII letter has no ASCII
/// whitespace, NUL, `/` or `>`; any other starts with `:`, `_` or a code point past ASCII, and
/// goes on with ASCII letters and digits, `-`, `.`, `:`, `_` and code points past ASCII.
fn valid_local(local: &str) -> bool {
    let mut chars = local.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_ascii_alphabetic() {
        return !local.contains(|c: char| c.is_ascii_whitespace() || matches!(c, '\0' | '/' | '>'));
    }
    (matches!(first, ':' | '_') || !first.is_ascii())
        && chars.all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':' | '_') || !c.is_ascii()
        })
}

/// The DOM's "validate and extract" for `method`: the prefix and local name of `name`, an
/// element's qualified name in the namespace `uri`; or the `InvalidCharacterError` of a name
/// that is none, the `NamespaceError` of a prefix the namespace does not allow.
fn validate_and_extract<'a>(
    context: &mut Context,
    method: &str,
    uri: Option<&str>,
    name: &'a str,
) -> JsResult<(Option<&'a str>, &'a str)> {
    const XML: &str = "http://www.w3.org/XML/1998/namespace";
    const XMLNS: &str = "http://www.w3.org/2000/xmlns/";
    let uri = uri.filter(|uri| !uri.is_empty());
    let (prefix, local) = split_name(name);
    if prefix.is_some_and(|p| !valid_prefix(p)) || !valid_local(local) {
        return Err(dom_error(
            context,
            &format!(
                "Failed to execute '{method}' on 'Document': The qualified name provided ('{name}') contains an invalid character."
            ),
            "InvalidCharacterError",
        ));
    }
    let xmlns = name == "xmlns" || prefix == Some("xmlns");
    if (prefix.is_some() && uri.is_none())
        || (prefix == Some("xml") && uri != Some(XML))
        || (xmlns && uri != Some(XMLNS))
        || (uri == Some(XMLNS) && !xmlns)
    {
        return Err(dom_error(
            context,
            &format!(
                "Failed to execute '{method}' on 'Document': The namespace and the qualified name provided ('{name}') do not go together."
            ),
            "NamespaceError",
        ));
    }
    Ok((prefix, local))
}

/// The element `local`, with `prefix`, in the namespace `uri`, for the document `this`: what
/// `createElementNS` makes, and `createElement` in an XML document. An HTML one is of a custom
/// element's class when that name was defined.
fn create_named(
    this: &JsValue,
    context: &mut Context,
    local: &str,
    uri: Option<&str>,
    prefix: Option<&str>,
) -> JsResult<JsValue> {
    if uri == Some(Namespace::HTML)
        && prefix.is_none()
        && let Some(class) = super::custom::class_of(context, local)
    {
        return super::custom::create(context, &class);
    }
    Ok(create_in(this, context, |dom| {
        dom.create_element_named(local, uri, prefix)
    }))
}

const DOCUMENT_METHODS: &[Method] = &[
    ("getAnimations", 0, super::animation::document_animations),
    ("createElement", 2, |this, args, cx| {
        let tag = arg_text(args, 0, cx)?;
        let doc = document_of(this, cx);
        let (html, xhtml) = read_dom(cx, |dom| {
            let xhtml = dom.content_type(doc) == "application/xhtml+xml";
            (dom.is_html_document(doc), xhtml)
        });
        if html {
            return create_element(this, cx, &tag, Namespace::Html);
        }
        // An XML document's keeps its name as it is, in no namespace but an XHTML one's.
        if !valid_local(&tag) {
            return Err(dom_error(
                cx,
                &format!(
                    "Failed to execute 'createElement' on 'Document': The tag name provided ('{tag}') is not a valid name."
                ),
                "InvalidCharacterError",
            ));
        }
        create_named(this, cx, &tag, xhtml.then_some(Namespace::HTML), None)
    }),
    ("createElementNS", 3, |this, args, cx| {
        let namespace = opt_string(args, 0, cx)?;
        let name = arg_text(args, 1, cx)?;
        let (prefix, local) =
            validate_and_extract(cx, "createElementNS", namespace.as_deref(), &name)?;
        create_named(this, cx, local, namespace.as_deref(), prefix)
    }),
    ("createTextNode", 1, |this, args, cx| {
        let content = arg_text(args, 0, cx)?;
        Ok(create_in(this, cx, |dom| dom.create_text(&content)))
    }),
    ("createCDATASection", 1, |this, args, cx| {
        let content = arg_text(args, 0, cx)?;
        Ok(create_in(this, cx, |dom| dom.create_text(&content)))
    }),
    ("createDocumentFragment", 0, |this, _, cx| {
        Ok(create_in(this, cx, Dom::create_fragment))
    }),
    ("createComment", 1, |this, args, cx| {
        let data = opt_string(args, 0, cx)?.unwrap_or_default();
        Ok(create_in(this, cx, |dom| dom.create_comment(&data)))
    }),
    // A target that is no XML name, or data that would end the instruction early, is refused.
    ("createProcessingInstruction", 2, |this, args, cx| {
        let target = arg_text(args, 0, cx)?;
        let data = arg_text(args, 1, cx)?;
        let name_start = |c: char| c.is_alphabetic() || c == '_' || c == ':';
        let valid = target.chars().next().is_some_and(name_start)
            && target
                .chars()
                .all(|c| name_start(c) || c.is_alphanumeric() || matches!(c, '-' | '.' | '\u{b7}'));
        if !valid || data.contains("?>") {
            return Err(dom_error(
                cx,
                "Failed to execute 'createProcessingInstruction' on 'Document': The target or data is not valid.",
                "InvalidCharacterError",
            ));
        }
        Ok(create_in(this, cx, |dom| {
            dom.create_processing_instruction(&target, &data)
        }))
    }),
    ("createAttribute", 1, |this, args, cx| {
        let name = arg_text(args, 0, cx)?;
        super::platform::attr_object(cx, &JsValue::null(), &name.to_ascii_lowercase(), "", this)
    }),
    // The old way to make an event: of the class named, made ready by its `init…Event`.
    ("createEvent", 1, |_, args, cx| {
        let named = arg_text(args, 0, cx).unwrap_or_default();
        let class = match named.trim_end_matches('s').to_ascii_lowercase().as_str() {
            "customevent" => "CustomEvent",
            "mouseevent" => "MouseEvent",
            "uievent" => "UIEvent",
            "keyboardevent" => "KeyboardEvent",
            "focusevent" => "FocusEvent",
            "inputevent" => "InputEvent",
            "wheelevent" => "WheelEvent",
            "pointerevent" => "PointerEvent",
            "touchevent" => "TouchEvent",
            "dragevent" => "DragEvent",
            "compositionevent" => "CompositionEvent",
            "messageevent" => "MessageEvent",
            "htmlevent" | "event" => "Event",
            _ => {
                return Err(dom_error(
                    cx,
                    &format!(
                        "Failed to execute 'createEvent' on 'Document': The provided event type ('{named}') is invalid."
                    ),
                    "NotSupportedError",
                ));
            }
        };
        let constructor = cx
            .global_object()
            .get(boa_engine::JsString::from(class), cx)?
            .as_object()
            .ok_or_else(|| type_error("no such event class"))?;
        Ok(constructor.construct(&[js_text("")], None, cx)?.into())
    }),
    ("createRange", 0, |_, _, cx| super::range::new_range(cx)),
    ("createNodeIterator", 3, |_, args, cx| {
        super::traversal::create(args, cx, false)
    }),
    ("createTreeWalker", 3, |_, args, cx| {
        super::traversal::create(args, cx, true)
    }),
    ("getElementById", 1, |this, args, cx| {
        let doc = document_of(this, cx);
        let found = super::with_arg_str(args, 0, cx, |cx, wanted| {
            Ok(read_dom(cx, |dom| dom.element_by_id(doc, wanted)))
        })?;
        Ok(wrap_opt(cx, found))
    }),
    ("getElementsByName", 1, |this, args, cx| {
        let wanted = arg_text(args, 0, cx)?;
        let doc = document_of(this, cx);
        let found = read_dom(cx, |dom| {
            dom.descendants(doc)
                .into_iter()
                .filter(|id| dom.get(*id).and_then(|n| n.attr("name")) == Some(wanted.as_str()))
                .collect()
        });
        Ok(super::node::node_list(found, cx))
    }),
    ("hasFocus", 0, |_, _, cx| {
        Ok(shared(cx).borrow().window_focused.into())
    }),
    ("importNode", 2, |this, args, cx| {
        let id = super::node_arg(args, 0, "importNode", "Document")?;
        if read_dom(cx, |dom| {
            matches!(dom.get(id).map(|n| &n.kind), Some(NodeKind::Document))
        }) {
            return Err(super::dom_error(
                cx,
                "不能导入文档节点",
                "NotSupportedError",
            ));
        }
        let deep = arg(args, 1).to_boolean();
        let doc = document_of(this, cx);
        let copy = with_dom(cx, |dom| {
            let copy = dom.clone_node(id, deep)?;
            dom.set_owner(copy, doc);
            Some(copy)
        });
        Ok(super::custom::wrap_copy(cx, copy))
    }),
    ("adoptNode", 1, |this, args, cx| {
        let node = arg(args, 0);
        let id = super::node_arg(args, 0, "adoptNode", "Document")?;
        if read_dom(cx, |dom| {
            matches!(dom.get(id).map(|n| &n.kind), Some(NodeKind::Document))
        }) {
            return Err(super::dom_error(
                cx,
                "不能转移文档节点",
                "NotSupportedError",
            ));
        }
        let doc = document_of(this, cx);
        with_dom(cx, |dom| {
            dom.note_adoption(id, doc);
            dom.detach(id);
            dom.set_owner(id, doc);
        });
        Ok(node)
    }),
    ("elementFromPoint", 2, |_, args, cx| {
        let x = arg(args, 0).to_number(cx)? as f32;
        let y = arg(args, 1).to_number(cx)? as f32;
        let found = crate::hit_test(&crate::layout_provider::fresh(cx).borrow(), x, y)
            .first()
            .copied();
        Ok(wrap_opt(cx, found))
    }),
    ("elementsFromPoint", 2, |this, args, cx| {
        let x = arg(args, 0).to_number(cx)? as f32;
        let y = arg(args, 1).to_number(cx)? as f32;
        let doc = document_of(this, cx);
        let shared = crate::layout_provider::fresh(cx);
        let (root, hit, hook) = {
            let state = shared.borrow();
            (
                state.dom.document_element(doc),
                crate::hit_test(&state, x, y),
                state.box_query_hook.clone(),
            )
        };
        // The element hit, then the elements around it whose box holds the point (an empty `body`
        // under absolute content does not), and the root element last, as Chromium lists them.
        let mut found: Vec<NodeId> = hit
            .into_iter()
            .enumerate()
            .filter(|(at, node)| {
                if *at == 0 {
                    return true;
                }
                if Some(*node) == root {
                    return false;
                }
                let rect = if let Some(hook) = &hook {
                    match hook(crate::BoxQuery::Rect(*node)) {
                        crate::BoxAnswer::Rect(rect) => rect,
                        _ => None,
                    }
                } else {
                    shared.borrow().rects.get(node).copied()
                };
                rect.is_some_and(|rect| rect.contains(x, y))
            })
            .map(|(_, node)| node)
            .collect();
        if let Some(root) = root.filter(|root| !found.is_empty() && found.last() != Some(root)) {
            found.push(root);
        }
        // A `sequence<Element>`: an array, not a `NodeList`.
        let found = found.into_iter().map(|id| wrap(cx, id)).collect();
        Ok(native::array(cx, found))
    }),
    ("caretRangeFromPoint", 2, |_, args, cx| {
        super::caret::range_from_point(cx, args)
    }),
    ("caretPositionFromPoint", 2, |_, args, cx| {
        super::caret::position_from_point(cx, args)
    }),
    ("getSelection", 0, |_, _, cx| super::range::selection(cx)),
    ("exitFullscreen", 0, |_, _, cx| {
        exit_fullscreen(cx, Some(false))?;
        native::settled(Ok(JsValue::undefined()), cx)
    }),
    ("webkitExitFullscreen", 0, |_, _, cx| {
        exit_fullscreen(cx, Some(true))?;
        native::settled(Ok(JsValue::undefined()), cx)
    }),
    ("webkitCancelFullScreen", 0, |_, _, cx| {
        exit_fullscreen(cx, Some(true))?;
        native::settled(Ok(JsValue::undefined()), cx)
    }),
    // `document.write` while the page is open: what it is given read into the body.
    ("write", 1, |this, args, cx| {
        let doc = document_of(this, cx);
        let mut markup = String::new();
        for value in args {
            markup.push_str(&text_of(value, cx)?);
        }
        // While the page is read, what a script writes to the page goes in where the parser is,
        // and so it does to a frame's document its own parser reads; a document of the script's
        // own making is no parser's.
        if crate::load::write(cx, doc, &markup) {
            return Ok(JsValue::undefined());
        }
        // A frame's document that is not open is opened by the write, as HTML says.
        let open = shared(cx).borrow().open_documents.contains_key(&doc);
        if !open && read_dom(cx, |dom| dom.iframe_host(doc).is_some()) {
            open_document(cx, doc);
        }
        if write_open(cx, doc, &markup) {
            return Ok(JsValue::undefined());
        }
        with_dom(cx, |dom| {
            let body = child_tagged(dom, doc, "body").unwrap_or(doc);
            crate::html::parse_into(dom, body, &markup);
        });
        Ok(JsValue::undefined())
    }),
    ("writeln", 1, |this, args, cx| {
        let mut with_newline = args.to_vec();
        with_newline.push(js_text("\n"));
        super::call_method(this, "write", &with_newline, cx)
    }),
    ("open", 0, |this, _, cx| {
        let doc = document_of(this, cx);
        if read_dom(cx, |dom| dom.document) != doc {
            open_document(cx, doc);
            return Ok(this.clone());
        }
        with_dom(cx, |dom| {
            if let Some(body) = child_tagged(dom, doc, "body") {
                dom.empty(body);
            }
        });
        Ok(this.clone())
    }),
    // The end of what is written to an open document: the parser reads it to the end, and the
    // frame holding it hears `load`.
    ("close", 0, |this, _, cx| {
        let doc = document_of(this, cx);
        let parser = shared(cx).borrow_mut().open_documents.remove(&doc);
        if let Some(mut parser) = parser {
            parser.finish();
            with_dom(cx, |dom| read_written(&mut parser, dom));
            super::iframe::document_closed(cx, doc);
        }
        Ok(JsValue::undefined())
    }),
    // The old editing commands: see `editing.rs`.
    ("execCommand", 3, |_, args, cx| {
        let command = arg_text(args, 0, cx)?;
        let value = opt_string(args, 2, cx)?.unwrap_or_default();
        Ok(crate::editing::exec_command(cx, &command, &value, false)?.into())
    }),
    ("queryCommandSupported", 1, |_, args, cx| {
        Ok(crate::editing::supported(&arg_text(args, 0, cx)?).into())
    }),
    ("queryCommandEnabled", 1, |_, args, cx| {
        let command = arg_text(args, 0, cx)?;
        Ok(crate::editing::enabled(cx, &command).into())
    }),
    ("queryCommandState", 1, |_, args, cx| {
        let command = arg_text(args, 0, cx)?;
        Ok(crate::editing::command_state(cx, &command).into())
    }),
    ("queryCommandValue", 1, |_, args, cx| {
        let command = arg_text(args, 0, cx)?;
        Ok(js_text(&crate::editing::command_value(cx, &command)))
    }),
    ("startViewTransition", 1, |_, args, cx| {
        let update = arg(args, 0);
        if update.is_callable() {
            verve::call(cx, &update, &JsValue::undefined(), &[])?;
        }
        let transition = native::object(cx);
        let done = native::settled(Ok(JsValue::undefined()), cx)?;
        for key in ["finished", "ready", "updateCallbackDone"] {
            super::set(&transition, key, done.clone(), cx)?;
        }
        let skip = function(cx, "skipTransition", 0, |_, _, _| Ok(JsValue::undefined()));
        super::set(&transition, "skipTransition", skip, cx)?;
        Ok(transition.into())
    }),
];

const DOCUMENT_ACCESSORS: &[Accessor] = &[
    (
        "documentElement",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let id = read_dom(cx, |dom| dom.document_element(doc));
            Ok(wrap_opt(cx, id))
        }),
        None,
    ),
    (
        "body",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let id = read_dom(cx, |dom| body_element(dom, doc));
            Ok(wrap_opt(cx, id))
        }),
        Some(|this, args, cx| {
            let doc = document_of(this, cx);
            // An `HTMLElement?`: anything else is a type error, a wrong element a hierarchy one.
            let value = arg(args, 0);
            let element = super::node_id(&value).filter(|id| {
                read_dom(cx, |dom| {
                    dom.get(*id)
                        .is_some_and(|n| n.namespace == Namespace::Html && n.is_element())
                })
            });
            if element.is_none() && !value.is_null() {
                return Err(verve::native::type_error(
                    "Failed to set the 'body' property on 'Document': The provided value is not of type 'HTMLElement'.",
                ));
            }
            let body = element.filter(|id| read_dom(cx, |dom| is_body_or_frameset(dom, *id)));
            let Some(body) = body else {
                return Err(dom_error(
                    cx,
                    "Failed to set the 'body' property on 'Document': The new body element is not a <body> or <frameset>.",
                    "HierarchyRequestError",
                ));
            };
            // In place of the body element there is, or else last in the document element.
            let (old, root) = read_dom(cx, |dom| {
                (body_element(dom, doc), dom.document_element(doc))
            });
            if old == Some(body) {
                return Ok(JsValue::undefined());
            }
            match (old, root) {
                (Some(old), _) => {
                    let parent = read_dom(cx, |dom| dom.parent(old)).unwrap_or(doc);
                    with_dom(cx, |dom| {
                        dom.insert_before(parent, body, Some(old));
                        dom.detach(old);
                    });
                }
                (None, Some(root)) => with_dom(cx, |dom| {
                    dom.append(root, body);
                }),
                (None, None) => {
                    return Err(dom_error(
                        cx,
                        "Failed to set the 'body' property on 'Document': There is no document element.",
                        "HierarchyRequestError",
                    ));
                }
            }
            Ok(JsValue::undefined())
        }),
    ),
    (
        "head",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let id = read_dom(cx, |dom| child_tagged(dom, doc, "head"));
            Ok(wrap_opt(cx, id))
        }),
        None,
    ),
    (
        "activeElement",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let id = read_dom(cx, |dom| {
                if doc != dom.document {
                    return None;
                }
                dom.focused
                    .filter(|f| dom.is_connected(*f))
                    .map(|f| dom.retarget(f, Some(doc)))
                    .or(Some(dom.body))
            });
            Ok(wrap_opt(cx, id))
        }),
        None,
    ),
    (
        "defaultView",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let window = read_dom(cx, |dom| doc == dom.document);
            // The window's own code (an isolated world's too) is handed its own global.
            if window && !super::frames::in_frame(cx) {
                return Ok(cx.global_object().into());
            }
            let viewer = super::frames::window_document(cx);
            Ok(super::window_proxy::seen_by(cx, viewer, doc))
        }),
        None,
    ),
    (
        "title",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let title = read_dom(cx, |dom| {
                dom.descendants(doc)
                    .into_iter()
                    .find(|n| {
                        dom.get(*n).is_some_and(|x| {
                            x.tag() == Some("title") && x.namespace == Namespace::Html
                        })
                    })
                    // Its child text, with ASCII whitespace stripped and collapsed (only
                    // ASCII: a vertical tab or a no-break space stays).
                    .map(|t| {
                        let text: String = (dom.children(t).iter())
                            .filter_map(|c| match dom.get(*c).map(|n| &n.kind) {
                                Some(crate::dom::NodeKind::Text(text)) => Some(text.as_ref()),
                                _ => None,
                            })
                            .collect();
                        text.split(|c: char| c.is_ascii_whitespace())
                            .filter(|word| !word.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
            });
            Ok(js_text(&title.unwrap_or_else(|| {
                let state = shared(cx);
                let state = state.borrow();
                if doc == state.dom.document {
                    state.title_fallback.clone()
                } else {
                    String::new()
                }
            })))
        }),
        Some(|this, args, cx| {
            let doc = document_of(this, cx);
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| {
                let found = dom
                    .descendants(doc)
                    .into_iter()
                    .find(|n| dom.get(*n).and_then(|x| x.tag()) == Some("title"));
                let title = match found {
                    Some(t) => t,
                    None => {
                        let t = dom.create_element("title");
                        if let Some(head) = child_tagged(dom, doc, "head") {
                            dom.append(head, t);
                        }
                        t
                    }
                };
                dom.set_text(title, &value);
            });
            let state = shared(cx);
            let mut state = state.borrow_mut();
            state.requests.push(crate::Request::Title(value));
            state.touch();
            Ok(JsValue::undefined())
        }),
    ),
    ("URL", Some(document_url), None),
    ("documentURI", Some(document_url), None),
    (
        "domain",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let state = shared(cx);
            let state = state.borrow();
            let url = state.document_url(state.origin_document(doc));
            Ok(js_text(url.host_str().unwrap_or("")))
        }),
        Some(|_, _, _| Ok(JsValue::undefined())),
    ),
    ("referrer", Some(|_, _, _| Ok(js_text(""))), None),
    (
        "lastModified",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let ms = shared(cx).borrow().last_modified.get(&doc).copied();
            format_last_modified(ms, cx)
        }),
        None,
    ),
    (
        "cookie",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            if !read_dom(cx, |dom| dom.has_window(doc)) {
                return Ok(js_text(""));
            }
            if let Some(jar) = jar_of(cx, doc)? {
                let url = shared(cx).borrow().document_url(doc).to_string();
                return Ok(js_text(&jar.get(&url)));
            }
            let global = cx.global_object();
            let jar = global.get(js_string!("__cookies"), cx)?;
            Ok(if jar.is_undefined() { js_text("") } else { jar })
        }),
        Some(|this, args, cx| {
            let doc = document_of(this, cx);
            let given = arg_text(args, 0, cx)?;
            if !read_dom(cx, |dom| dom.has_window(doc)) {
                return Ok(JsValue::undefined());
            }
            if let Some(jar) = jar_of(cx, doc)? {
                let url = shared(cx).borrow().document_url(doc).to_string();
                jar.set(&url, &given);
                return Ok(JsValue::undefined());
            }
            let pair = given.split(';').next().unwrap_or("").trim().to_owned();
            let Some((name, _)) = pair.split_once('=') else {
                return Ok(JsValue::undefined());
            };
            let global = cx.global_object();
            let jar = global.get(js_string!("__cookies"), cx)?;
            let jar = if jar.is_undefined() {
                String::new()
            } else {
                text_of(&jar, cx)?
            };
            let expired = given.to_ascii_lowercase().contains("max-age=0")
                || given
                    .to_ascii_lowercase()
                    .contains("expires=thu, 01 jan 1970");
            let mut kept: Vec<String> = jar
                .split("; ")
                .filter(|c| !c.is_empty() && !c.starts_with(&format!("{}=", name.trim())))
                .map(str::to_owned)
                .collect();
            if !expired {
                kept.push(pair);
            }
            hidden(
                &global,
                js_string!("__cookies"),
                js_text(&kept.join("; ")),
                cx,
            )?;
            Ok(JsValue::undefined())
        }),
    ),
    (
        "readyState",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            Ok(js_text(
                crate::load::ready_of(&shared(cx).borrow(), doc).name(),
            ))
        }),
        None,
    ),
    (
        "visibilityState",
        Some(|_, _, cx| {
            let hidden = shared(cx).borrow().hidden;
            Ok(js_text(if hidden { "hidden" } else { "visible" }))
        }),
        None,
    ),
    (
        "hidden",
        Some(|_, _, cx| Ok(shared(cx).borrow().hidden.into())),
        None,
    ),
    (
        "compatMode",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let is_quirky = read_dom(cx, |dom| dom.is_in_quirks_mode(doc));
            Ok(js_text(if is_quirky {
                "BackCompat"
            } else {
                "CSS1Compat"
            }))
        }),
        None,
    ),
    ("characterSet", Some(character_set), None),
    ("charset", Some(character_set), None),
    ("inputEncoding", Some(character_set), None),
    (
        "contentType",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            Ok(js_text(&read_dom(cx, |dom| {
                dom.content_type(doc).to_owned()
            })))
        }),
        None,
    ),
    // SVG's: the document element, when that is an `<svg>`.
    (
        "rootElement",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let id = read_dom(cx, |dom| {
                dom.document_element(doc).filter(|root| {
                    dom.get(*root)
                        .is_some_and(|n| n.namespace == Namespace::Svg && n.tag() == Some("svg"))
                })
            });
            Ok(wrap_opt(cx, id))
        }),
        None,
    ),
    (
        "designMode",
        Some(|_, _, cx| {
            Ok(js_text(if read_dom(cx, |dom| dom.design_mode) {
                "on"
            } else {
                "off"
            }))
        }),
        Some(|_, args, cx| {
            let on = arg_text(args, 0, cx)?.eq_ignore_ascii_case("on");
            with_dom(cx, |dom| dom.design_mode = on);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "dir",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let dir = read_dom(cx, |dom| {
                let html = html_element(dom, doc)?;
                let dir = dom.get_attr(html, "dir")?.to_ascii_lowercase();
                matches!(dir.as_str(), "ltr" | "rtl" | "auto").then_some(dir)
            });
            Ok(js_text(dir.as_deref().unwrap_or("")))
        }),
        Some(|this, args, cx| {
            let doc = document_of(this, cx);
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| {
                if let Some(html) = html_element(dom, doc) {
                    dom.set_attr(html, "dir", &value);
                }
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "fgColor",
        Some(|this, _, cx| body_color(this, cx, "text")),
        Some(|this, args, cx| set_body_color(this, args, cx, "text")),
    ),
    (
        "bgColor",
        Some(|this, _, cx| body_color(this, cx, "bgcolor")),
        Some(|this, args, cx| set_body_color(this, args, cx, "bgcolor")),
    ),
    (
        "linkColor",
        Some(|this, _, cx| body_color(this, cx, "link")),
        Some(|this, args, cx| set_body_color(this, args, cx, "link")),
    ),
    (
        "vlinkColor",
        Some(|this, _, cx| body_color(this, cx, "vlink")),
        Some(|this, args, cx| set_body_color(this, args, cx, "vlink")),
    ),
    (
        "alinkColor",
        Some(|this, _, cx| body_color(this, cx, "alink")),
        Some(|this, args, cx| set_body_color(this, args, cx, "alink")),
    ),
    (
        "currentScript",
        // The script running is its own document's current one only.
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let current = shared(cx).borrow().load.current_script;
            let current =
                current.filter(|node| read_dom(cx, |dom| dom.node_document(*node)) == doc);
            Ok(current.map_or(JsValue::null(), |node| super::node::wrap(cx, node)))
        }),
        None,
    ),
    ("fullscreenEnabled", Some(|_, _, _| Ok(true.into())), None),
    (
        "webkitFullscreenEnabled",
        Some(|_, _, _| Ok(true.into())),
        None,
    ),
    (
        "pictureInPictureEnabled",
        Some(|_, _, _| Ok(false.into())),
        None,
    ),
    (
        "fullscreenElement",
        Some(|_, _, cx| {
            let id = read_dom(cx, |dom| dom.fullscreen());
            Ok(wrap_opt(cx, id))
        }),
        None,
    ),
    (
        "webkitFullscreenElement",
        Some(|_, _, cx| {
            let id = read_dom(cx, |dom| dom.fullscreen());
            Ok(wrap_opt(cx, id))
        }),
        None,
    ),
    (
        "webkitCurrentFullScreenElement",
        Some(|_, _, cx| {
            let id = read_dom(cx, |dom| dom.fullscreen());
            Ok(wrap_opt(cx, id))
        }),
        None,
    ),
    (
        "fullscreen",
        Some(|_, _, cx| Ok(read_dom(cx, |dom| dom.fullscreen().is_some()).into())),
        None,
    ),
    (
        "webkitIsFullScreen",
        Some(|_, _, cx| Ok(read_dom(cx, |dom| dom.fullscreen().is_some()).into())),
        None,
    ),
    (
        "pointerLockElement",
        Some(|_, _, _| Ok(JsValue::null())),
        None,
    ),
    (
        "scrollingElement",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let id = read_dom(cx, |dom| dom.document_element(doc));
            Ok(wrap_opt(cx, id))
        }),
        None,
    ),
    (
        "doctype",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            let id = read_dom(cx, |dom| {
                dom.children(doc)
                    .iter()
                    .copied()
                    .find(|c| matches!(dom.get(*c).map(|n| &n.kind), Some(NodeKind::Doctype(_))))
            });
            Ok(wrap_opt(cx, id))
        }),
        None,
    ),
    (
        "implementation",
        Some(|_, _, cx| Ok(native_instance(cx, "DOMImplementation", Kind::Plain, 0).into())),
        None,
    ),
    (
        "all",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            super::live::all_collection(this, cx, move |dom| {
                dom.descendants(doc)
                    .into_iter()
                    .filter(|n| dom.get(*n).is_some_and(|x| x.is_element()))
                    .collect()
            })
        }),
        None,
    ),
    (
        "forms",
        Some(|this, _, cx| tagged_collection(this, cx, "forms", &["form"])),
        None,
    ),
    (
        "images",
        Some(|this, _, cx| tagged_collection(this, cx, "images", &["img"])),
        None,
    ),
    (
        "scripts",
        Some(|this, _, cx| tagged_collection(this, cx, "scripts", &["script"])),
        None,
    ),
    (
        "links",
        Some(|this, _, cx| {
            let doc = document_of(this, cx);
            super::live::same_collection(this, "links", cx, move |dom| {
                let is_link = |n: &NodeId| {
                    matches!(dom.get(*n).and_then(|x| x.tag()), Some("a" | "area"))
                        && dom.get_attr(*n, "href").is_some()
                };
                dom.descendants(doc).into_iter().filter(is_link).collect()
            })
        }),
        None,
    ),
    ("styleSheets", Some(super::cssom::style_sheets), None),
    (
        "adoptedStyleSheets",
        Some(super::cssom::adopted_sheets),
        Some(super::cssom::set_adopted_sheets),
    ),
    (
        "fonts",
        Some(|_, _, cx| super::fonts::document_fonts(cx)),
        None,
    ),
    (
        "timeline",
        Some(|_, _, cx| {
            let timeline = native::object(cx);
            let now = verve::now(cx);
            super::set(&timeline, "currentTime", now, cx)?;
            Ok(timeline.into())
        }),
        None,
    ),
];

fn tagged_collection(
    this: &JsValue,
    context: &mut Context,
    key: &'static str,
    tags: &'static [&'static str],
) -> JsResult<JsValue> {
    let doc = document_of(this, context);
    super::live::same_collection(this, key, context, move |dom| {
        dom.descendants(doc)
            .into_iter()
            .filter(|n| {
                dom.get(*n)
                    .and_then(|x| x.tag())
                    .is_some_and(|t| tags.contains(&t))
            })
            .collect()
    })
}

// ─── DOMParser ──────────────────────────────────────────────────────────────────────────────

const DOM_PARSER_METHODS: &[Method] = &[
    // A document of its own, holding what `text` says: an HTML page read by the HTML parser,
    // or an XML document by the XML parser — one saying what was wrong when it is not
    // well-formed.
    ("parseFromString", 2, |_, args, cx| {
        let markup = arg_text(args, 0, cx)?;
        let kind = arg_text(args, 1, cx)?;
        if !matches!(
            kind.as_str(),
            "text/html"
                | "text/xml"
                | "application/xml"
                | "application/xhtml+xml"
                | "image/svg+xml"
        ) {
            return Err(type_error(format!(
                "Failed to execute 'parseFromString' on 'DOMParser': The provided value '{kind}' is not a valid enum value of type DOMParserSupportedType."
            )));
        }
        let (doc, templates) = with_dom(cx, |dom| {
            if kind == "text/html" {
                let (doc, ..) = dom.create_html_document();
                crate::html::parse_document(dom, doc, &markup);
                return (doc, Vec::new());
            }
            match crate::xml::read(dom, &markup, &kind) {
                Ok(read) => (read.doc, read.templates),
                Err(complaint) => (
                    crate::xml::error_document(dom, &kind, &complaint),
                    Vec::new(),
                ),
            }
        });
        for template in templates {
            super::template::template_target(cx, template);
        }
        Ok(wrap(cx, doc))
    }),
];

// ─── XMLSerializer, DOMImplementation ───────────────────────────────────────────────────────

const SERIALIZER_METHODS: &[Method] = &[("serializeToString", 1, |_, args, cx| {
    let id = node_of(&arg(args, 0))?;
    Ok(js_text(&read_dom(cx, |dom| {
        match dom.get(id).map(|n| &n.kind) {
            Some(NodeKind::Document | NodeKind::Fragment) => crate::html::inner_xml(dom, id),
            Some(_) => crate::html::outer_xml(dom, id),
            None => String::new(),
        }
    })))
})];

/// A new HTML document: `<html>` with a `<head>` (and its `<title>`) and a `<body>`.
pub fn html_document(context: &mut Context, title: Option<&str>) -> JsValue {
    let doc = with_dom(context, |dom| {
        let (doc, _, head, _) = dom.create_html_document();
        let doctype = dom.create_doctype("html");
        let first = dom.children(doc).first().copied();
        dom.insert_before(doc, doctype, first);
        if let Some(title) = title {
            let element = dom.create_element("title");
            dom.set_text(element, title);
            dom.append(head, element);
        }
        doc
    });
    wrap(context, doc)
}

const IMPLEMENTATION_METHODS: &[Method] = &[
    ("createHTMLDocument", 1, |_, args, cx| {
        let title = opt_string(args, 0, cx)?;
        Ok(html_document(cx, title.as_deref()))
    }),
    // An XML document: of XHTML's or SVG's type in their namespace, else `application/xml`;
    // with the doctype, and then the element, it is given.
    ("createDocument", 3, |_, args, cx| {
        let namespace = opt_string(args, 0, cx)?;
        let name = opt_string(args, 1, cx)?.unwrap_or_default();
        let doctype = node_id(&arg(args, 2));
        if !name.is_empty() {
            validate_and_extract(cx, "createDocument", namespace.as_deref(), &name)?;
        }
        let content_type = match namespace.as_deref() {
            Some(Namespace::HTML) => "application/xhtml+xml",
            Some(Namespace::SVG) => "image/svg+xml",
            _ => "application/xml",
        };
        let doc = with_dom(cx, |dom| dom.create_xml_document(content_type, false));
        // Its object first, of this realm's classes: a doctype that has one links to it when it
        // is moved in, and a document with no window has no realm of its own to say.
        let object = wrap(cx, doc);
        with_dom(cx, |dom| {
            let doctype = doctype
                .filter(|d| matches!(dom.get(*d).map(|n| &n.kind), Some(NodeKind::Doctype(_))));
            if let Some(doctype) = doctype {
                dom.append(doc, doctype);
            }
            if !name.is_empty() {
                let (prefix, local) = split_name(&name);
                let root = dom.create_element_named(local, namespace.as_deref(), prefix);
                dom.append(doc, root);
            }
        });
        Ok(object)
    }),
    ("createDocumentType", 3, |_, args, cx| {
        let name = arg_text(args, 0, cx)?;
        let public = arg_text(args, 1, cx)?;
        let system = arg_text(args, 2, cx)?;
        let id = with_dom(cx, |dom| {
            let id = dom.create_doctype(&name);
            dom.set_doctype_ids(id, &public, &system);
            id
        });
        Ok(wrap(cx, id))
    }),
    ("hasFeature", 0, |_, _, _| Ok(true.into())),
];

/// Exits fullscreen mode if active, clearing Top Layer / `:fullscreen` state and firing
/// `fullscreenchange` (or `webkitfullscreenchange` when entered via a prefixed call).
pub(crate) fn exit_fullscreen(cx: &mut Context, prefixed: Option<bool>) -> JsResult<bool> {
    let (was, event, doc) = {
        let state = shared(cx);
        let mut state = state.borrow_mut();
        let use_prefixed = prefixed.unwrap_or(state.fullscreen_prefixed);
        let was = state.dom.set_fullscreen(None);
        state.fullscreen_prefixed = false;
        if was.is_some() {
            state.requests.push(crate::Request::Fullscreen(None));
        }
        let event = if use_prefixed {
            "webkitfullscreenchange"
        } else {
            "fullscreenchange"
        };
        (was, event, state.dom.document)
    };
    let Some(id) = was else {
        return Ok(false);
    };
    let target = if read_dom(cx, |dom| dom.is_connected(id)) {
        id
    } else {
        doc
    };
    super::events::fire_at(
        cx,
        target,
        "Event",
        event,
        &[("bubbles", true.into())],
        false,
    )?;
    Ok(true)
}

pub fn install(context: &mut Context) -> JsResult<()> {
    install_documents(context)?;
    install_parser_classes(context)?;
    Ok(())
}

/// `document.location`'s getter: its window's `location`, for a document a window shows (the
/// window's, a frame's); `null` for any other. A document's object has it as its own property
/// (see `legacy`).
pub(super) fn location_get(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let doc = document_of(this, cx);
    if read_dom(cx, |dom| doc == dom.document) {
        let window = verve::world_global(cx, verve::MAIN_WORLD);
        return match window {
            Some(window) if super::frames::in_frame(cx) => window.get(js_string!("location"), cx),
            _ => cx.global_object().get(js_string!("location"), cx),
        };
    }
    if !super::frames::may_reach(cx, doc) {
        return Ok(JsValue::null());
    }
    match super::frames::window_of(cx, doc)? {
        Some(window) => window.get(js_string!("location"), cx),
        None => Ok(JsValue::null()),
    }
}

/// `document.location`'s setter: navigates, as setting `location.href` does.
pub(super) fn location_set(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let href = arg_text(args, 0, cx)?;
    super::window::navigate(cx, &href, false)?;
    Ok(JsValue::undefined())
}

fn install_documents(context: &mut Context) -> JsResult<()> {
    let (_, document) = webidl_class(
        context,
        WebIdlClass {
            name: "Document",
            length: 0,
            // `new Document()`: an empty XML document of its own.
            construct: |new_target, _, cx| {
                let prototype = super::prototype_of_target(new_target, cx)?;
                let id = with_dom(cx, |dom| dom.create_xml_document("application/xml", true));
                let host = super::node::host_id_of(id);
                let object = super::legacy::node_object(cx, id, prototype, host, None);
                super::node::adopt(cx, id, &object);
                Ok(object.into())
            },
            parent: Some("Node"),
            methods: DOCUMENT_METHODS,
            accessors: DOCUMENT_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    extend_prototype(
        context,
        &document,
        PARENT_NODE_METHODS,
        PARENT_NODE_ACCESSORS,
    )?;
    for name in ["HTMLDocument", "XMLDocument"] {
        webidl_class(
            context,
            WebIdlClass {
                name,
                length: 0,
                construct: illegal_constructor,
                parent: Some("Document"),
                methods: &[],
                accessors: &[],
                statics: &[],
                global: true,
            },
        )?;
    }
    Ok(())
}

fn install_parser_classes(context: &mut Context) -> JsResult<()> {
    webidl_class(
        context,
        WebIdlClass {
            name: "DOMParser",
            length: 0,
            construct: |new_target, _, cx| {
                Ok(handle_instance(new_target, Kind::Plain, 0, cx)?.into())
            },
            parent: None,
            methods: DOM_PARSER_METHODS,
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;
    webidl_class(
        context,
        WebIdlClass {
            name: "XMLSerializer",
            length: 0,
            construct: |new_target, _, cx| {
                Ok(handle_instance(new_target, Kind::Plain, 0, cx)?.into())
            },
            parent: None,
            methods: SERIALIZER_METHODS,
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;
    webidl_class(
        context,
        WebIdlClass {
            name: "DOMImplementation",
            length: 0,
            construct: illegal_constructor,
            parent: None,
            methods: IMPLEMENTATION_METHODS,
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;
    Ok(())
}
