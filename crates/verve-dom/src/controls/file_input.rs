//! `<input type=file>`: asking for files, what `files` and `value` answer, and what a chosen or
//! dismissed dialog fires (P32; observed in Electron 39.8.10 with `DOM.setFileInputFiles`).
//!
//! A press asks the embedder for files ([`crate::Request::ChooseFiles`]); it answers with
//! [`Document::choose_files`] or [`Document::cancel_files`]. Chosen files that differ from the
//! ones held replace them and fire `input` then `change`; the same files, or a dismissed dialog,
//! fire `cancel` and leave `files` alone. `value` is the first file's name behind
//! `C:\fakepath\`, and only `''` can be assigned to it (which empties the list).

use std::path::PathBuf;

use boa_engine::{Context, JsResult, JsValue};

use crate::bind::element::input_type;
use crate::bind::node::{read_dom, with_dom};
use crate::dom::{Dom, NodeId};
use crate::state::{class_prototype, shared};
use crate::{Document, Request, bind};

/// Whether `id` is an `<input type=file>`.
pub(crate) fn is_file_input(context: &Context, id: NodeId) -> bool {
    read_dom(context, |dom| {
        dom.get(id).and_then(|n| n.tag()) == Some("input") && input_type(dom, id) == "file"
    })
}

/// What a press on a file input asks the embedder for: the input, whether it takes several files
/// and its `accept` attribute as written.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FileRequest {
    pub node: NodeId,
    pub multiple: bool,
    pub accept: String,
}

impl Dom {
    /// The files a `type=file` input holds, as chosen.
    pub fn chosen_files(&self, id: NodeId) -> &[PathBuf] {
        self.files.get(&id).map_or(&[], Vec::as_slice)
    }
}

/// A file input's `value`: the first file's name behind the fake folder a page is told; `None`
/// for any other element.
pub(crate) fn value(dom: &Dom, id: NodeId) -> Option<String> {
    if dom.get(id).and_then(|n| n.tag()) != Some("input") || input_type(dom, id) != "file" {
        return None;
    }
    let first = dom.files.get(&id).and_then(|paths| paths.first());
    let slash = char::from(0x5c);
    let name = first.and_then(|path| path.file_name());
    Some(name.map_or_else(String::new, |name| {
        format!("C:{slash}fakepath{slash}{}", name.to_string_lossy())
    }))
}

/// What `value` answers for `id`: a file input's fake path, or the field's own text.
pub(crate) fn value_of(dom: &Dom, id: NodeId) -> String {
    value(dom, id).unwrap_or_else(|| {
        if dom.get(id).and_then(|n| n.tag()) == Some("input") {
            dom.input_value(id)
        } else {
            dom.value(id)
        }
    })
}

/// The getter of a field's `value`.
pub(crate) fn field_value(this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let id = bind::node_of(this)?;
    Ok(verve::native::js_text(&read_dom(context, |dom| {
        value_of(dom, id)
    })))
}

/// A press on the file input `id`: the embedder is asked for files.
pub(crate) fn ask(context: &mut Context, id: NodeId) {
    let (multiple, accept) = read_dom(context, |dom| {
        let multiple = dom.get(id).is_some_and(|n| n.attr("multiple").is_some());
        (multiple, dom.get_attr(id, "accept").unwrap_or_default())
    });
    let request = Request::ChooseFiles(FileRequest {
        node: id,
        multiple,
        accept,
    });
    shared(context).borrow_mut().requests.push(request);
}

/// `input.files`: the same `FileList` until the files change, `null` for any other input.
pub(crate) fn files_of(context: &mut Context, id: NodeId) -> JsValue {
    if !is_file_input(context, id) {
        return JsValue::null();
    }
    if let Some(list) = shared(context).borrow().file_lists.get(&id) {
        return list.clone().into();
    }
    let paths = read_dom(context, |dom| {
        dom.files.get(&id).cloned().unwrap_or_default()
    });
    let mut budget = crate::clipboard::TOTAL_LIMIT;
    let files = (paths.iter())
        .filter_map(|path| crate::clipboard::file_object(context, path, &mut budget))
        .map(JsValue::from)
        .collect();
    let list = verve::native::array(context, files);
    let Some(object) = list.as_object() else {
        return list;
    };
    let proto = class_prototype(context, "FileList");
    object.set_prototype_in(Some(proto), context.heap_mut());
    shared(context).borrow_mut().file_lists.insert(id, object);
    list
}

/// Assigns `value` of any field: on a file input only the empty string is allowed, and it empties
/// the list; on anything else this does nothing.
pub(crate) fn set_value(context: &mut Context, id: NodeId, value: &str) -> JsResult<()> {
    if !is_file_input(context, id) {
        return Ok(());
    }
    if !value.is_empty() {
        let message = "Failed to set the 'value' property on 'HTMLInputElement': This input \
                       element accepts a filename, which may only be programmatically set to \
                       the empty string.";
        return Err(bind::dom_error(context, message, "InvalidStateError"));
    }
    hold(context, id, Vec::new());
    Ok(())
}

/// Assigns `files`: the host files of a list (a drop's `dataTransfer.files`) become the input's,
/// with no event. Anything else, and any other input, leaves it as it was.
pub(crate) fn set_files(context: &mut Context, id: NodeId, list: &JsValue) -> JsResult<JsValue> {
    if is_file_input(context, id)
        && let Some(items) = list
            .as_object()
            .map(|_| verve::native::list_of(list, context))
    {
        let items = items?;
        let paths: Vec<PathBuf> = (items.iter())
            .filter_map(|file| verve::blob::path_of_file(file, context))
            .collect();
        hold(context, id, paths);
        // `files` answers the very files given, those a script made too; only the ones on disk
        // have a path for the page's submission to send.
        let list = verve::native::array(context, items);
        if let Some(object) = list.as_object() {
            let proto = class_prototype(context, "FileList");
            object.set_prototype_in(Some(proto), context.heap_mut());
            shared(context).borrow_mut().file_lists.insert(id, object);
        }
    }
    Ok(JsValue::undefined())
}

/// `form.reset()`: the file inputs of the form hold no files (Chromium empties them).
pub(crate) fn reset(context: &mut Context, form: NodeId) {
    let held = read_dom(context, |dom| {
        let controls = bind::element::form_controls(dom, form);
        (controls.into_iter())
            .filter(|control| dom.files.contains_key(control))
            .collect::<Vec<_>>()
    });
    for control in held {
        hold(context, control, Vec::new());
    }
}

fn hold(context: &mut Context, id: NodeId, paths: Vec<PathBuf>) {
    shared(context).borrow_mut().file_lists.remove(&id);
    with_dom(context, |dom| {
        if paths.is_empty() {
            dom.files.remove(&id);
        } else {
            dom.files.insert(id, paths);
        }
        dom.mark(id);
    });
}

impl Document {
    /// The files a person chose for the file input `node`. A single-file input keeps the first.
    /// The same files as it holds, or none, count as a dismissed dialog.
    pub fn choose_files(&self, runtime: &mut verve::Runtime, node: NodeId, paths: Vec<PathBuf>) {
        let context = runtime.context();
        if !is_file_input(context, node) {
            return;
        }
        let multiple = read_dom(context, |dom| {
            dom.get(node).is_some_and(|n| n.attr("multiple").is_some())
        });
        let mut paths = paths;
        if !multiple {
            paths.truncate(1);
        }
        let same = read_dom(context, |dom| dom.files.get(&node) == Some(&paths));
        if paths.is_empty() || same {
            self.cancel_files(runtime, node);
            return;
        }
        hold(context, node, paths);
        self.fire_input_and_change(runtime, node);
        runtime.run_microtasks();
    }

    /// The dialog for the file input `node` was dismissed: `cancel`, and the files stay.
    pub fn cancel_files(&self, runtime: &mut verve::Runtime, node: NodeId) {
        if is_file_input(runtime.context(), node) {
            // Chromium bubbles a file input's `cancel`, unlike `<dialog>`'s.
            self.fire(
                runtime,
                node,
                "Event",
                "cancel",
                &[("bubbles", true.into()), ("cancelable", false.into())],
            );
        }
        runtime.run_microtasks();
    }
}
