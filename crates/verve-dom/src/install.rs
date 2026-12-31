use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;

use boa_engine::{Context, JsResult, js_string};

use crate::state::{Shared, SheetOwner, SheetRecord, State};
use crate::{Document, Environment, Options, bind, css, editing, load, schemes};

/// Process-wide parsed user-agent stylesheet shared across documents via `Arc<Rule>`.
fn user_agent_sheet() -> css::Sheet {
    static SHEET: OnceLock<css::Sheet> = OnceLock::new();
    SHEET
        .get_or_init(|| css::Sheet::of_user_agent(css::USER_AGENT_SHEET))
        .clone()
}

/// What the user agent's sheet is followed by for a document in quirks mode.
pub(crate) fn quirks_sheet() -> css::Sheet {
    static SHEET: OnceLock<css::Sheet> = OnceLock::new();
    SHEET
        .get_or_init(|| css::Sheet::of_user_agent(css::QUIRKS_SHEET))
        .clone()
}

/// Gives the runtime a document: `window` (the global object, made a `Window`), `document`,
/// and the classes and functions of the web platform (see the README for the list). Answers
/// the handle whoever draws the document keeps. A runtime has one document; installing again
/// answers the one it has.
pub fn install(runtime: &mut verve::Runtime, mut options: Options) -> Result<Document, String> {
    if let Some(document) = Document::of(runtime) {
        return Ok(document);
    }
    let url = url::Url::parse(&options.url)
        .or_else(|_| url::Url::parse("about:blank"))
        .map_err(|e| e.to_string())?;
    // A page reads no local file until a `file:` document has started loading.
    runtime.set_local_modules(false);
    // A page may not set the headers only the browser sets, nor read `Set-Cookie`.
    runtime.set_web_page(true);
    runtime.set_secure_context_check(bind::window::secure_context);
    // 身份只交给运行时一次，避免新建世界时用旧选项覆盖已校验的值。
    if let Some(agent) = options.user_agent {
        runtime.set_user_agent(agent);
    }
    if let Some(language) = &options.language {
        runtime.set_page_language(language);
    }
    let context = runtime.context();
    let state: Shared = Rc::new(RefCell::new(State::new(url)));
    {
        let mut s = state.borrow_mut();
        s.env = Environment {
            width: options.viewport.0,
            height: options.viewport.1,
            device_pixel_ratio: options.device_pixel_ratio,
            dark: options.dark,
            ..Environment::default()
        };
        s.frame_clock = options.frames;
        s.title_fallback = options.title.clone();
        s.schemes = schemes::Schemes::new(&options.standard_schemes, &options.secure_schemes);
        s.framing_allowed = options.framing_allowed.clone();
        s.universal_access = !options.web_security;
        let frame_sandbox = options
            .remote_frame
            .as_ref()
            .map_or(crate::SandboxFlags::NONE, |ctx| ctx.sandbox);
        s.inherited_sandbox = options.sandbox_flags.restrict(frame_sandbox);
        s.remote_frame = options.remote_frame.take();
        s.load.loader = options.loader.take().map(Rc::from);
        s.cookies = options.cookies.take().map(Rc::from);
        s.permissions = options.permissions.take().map(Rc::from);
        s.media.autoplay_policy = options.autoplay_policy;
        s.media.can_play = options.media_can_play.take();
        s.load.active = s.load.loader.is_some();
        let document = s.dom.document;
        if options.user_agent_sheet {
            s.sheets.push(SheetRecord {
                owner: SheetOwner::UserAgent,
                sheet: user_agent_sheet(),
                tree: document,
            });
        }
        for (name, text) in &options.stylesheets {
            s.sheets.push(SheetRecord {
                owner: SheetOwner::Embedder(name.clone()),
                sheet: css::Sheet::parse(text),
                tree: document,
            });
        }
    }
    context.insert_data(state.clone());
    install_realm_hooks(context);
    install_classes(context).map_err(|error| verve::describe(context, &error))?;
    let storage = options.storage;
    if let Some(storage) = storage {
        let mut s = state.borrow_mut();
        s.local = storage.load();
        s.storage = Some(storage);
    }
    // A page's workers are new realms: they have Node where the host says so, not because the
    // kernel's own default (`verve run`'s) is to give it.
    #[cfg(feature = "web-worker")]
    runtime.set_workers_node(options.workers_node);
    // An error a listener, a timer or a callback throws is the window's `error` event first.
    runtime.set_error_reporter(Some(load::report_to_window));
    runtime.set_import_base(Some(import_base(&state)));
    #[cfg(feature = "web-worker")]
    load::install_worker_source(runtime, &state);
    // Its workers have `XMLHttpRequest`.
    #[cfg(feature = "web-worker")]
    runtime.set_worker_setup(Some(crate::worker::install));
    runtime.run_microtasks();
    Document::of(runtime).ok_or_else(|| "the document did not install".to_owned())
}

/// Where a relative `import()` resolves against when its script has no address of its own (a
/// script run from outside, `executeJavaScript`'s) or is the document's (an inline one): the
/// document's base URL, `<base href>` included, as HTML's fallback base URL has it.
fn import_base(state: &Shared) -> verve::ImportBase {
    let state = Rc::clone(state);
    Rc::new(move |importer: Option<&url::Url>| {
        // The state held for a change cannot say: nothing resolves, rather than against the
        // process's working directory, which no page has to do with.
        let Ok(state) = state.try_borrow() else {
            return url::Url::parse("about:blank").ok();
        };
        // The document's own: its address now, or one it has had since it loaded (`pushState`,
        // `replaceState`, a fragment). A script or handler is named after the address at the time
        // it was compiled, and still belongs to the document. The history would not do:
        // `replaceState` takes the old address out of it.
        let own = |importer: &url::Url| {
            *importer == state.url || state.addresses.iter().any(|a| a == importer.as_str())
        };
        if importer.is_some_and(|importer| !own(importer)) {
            return None;
        }
        let base = state.base_url();
        let resolves = !base.cannot_be_a_base() && !matches!(base.scheme(), "blob" | "javascript");
        // A document that cannot be a base (`about:blank`, `data:`, `blob:`) resolves no
        // relative specifier: not against the process's working directory either.
        Some(if resolves {
            base
        } else {
            url::Url::parse("about:blank").ok()?
        })
    })
}

pub(crate) fn install_classes(context: &mut Context) -> JsResult<()> {
    bind::events::install(context)?;
    bind::node::install(context)?;
    bind::element::install(context)?;
    bind::document::install(context)?;
    bind::window::install(context)?;
    bind::fetch::install(context)?;
    load::install(context)?;
    bind::platform::install(context)?;
    bind::mse::install(context)?;
    bind::permissions::install(context)?;
    bind::observers::install(context)?;
    bind::xhr::install(context)?;
    bind::file_reader::install(context)?;
    bind::animation::install(context)?;
    bind::traversal::install(context)?;
    bind::validation::install(context)?;
    bind::numeric::install(context)?;
    bind::events::install_handlers(context)?;
    bind::install_constants(context)?;
    editing::install(context)?;
    let document_id = bind::frames::window_document(context);
    let document = bind::node::wrap(context, document_id);
    context.register_global_property(
        js_string!("document"),
        document,
        boa_engine::property::Attribute::ENUMERABLE,
    )?;
    Ok(())
}

fn install_realm_hooks(context: &mut Context) {
    verve::dom_events::set_world_counterpart(context, |target, cx| {
        Ok(bind::node_id(target).map(|id| bind::node::wrap(cx, id)))
    });
    verve::origin::set_host_origin_extractor(context, bind::origin::extract);
    verve::messaging::set_realm_active_check(context, |cx| {
        let doc = bind::frames::window_document(cx);
        crate::state::shared(cx).borrow().fully_active(doc)
    });
}
