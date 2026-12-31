//! 将页面排队的资源请求交给加载器，保留发起文档和跨域模式。

use url::Url;
use verve::browser_net::RequestSource;

use super::{CorsMode, Destination, Wait, modules, net};
use crate::{Document, FontOutcome, Request};

impl Document {
    /// 仅在新文档的首个请求提交表单。后续跳转由网络层根据响应码决定方法。
    pub fn navigate_form(
        &self,
        runtime: &mut verve::Runtime,
        url: &str,
        source: RequestSource,
        post: crate::FormPost,
    ) {
        self.navigate(runtime, url, source, Some(post), |_| {});
    }

    /// Dispatches any newly queued image/font load requests (e.g. discovered during layout's
    /// `sync_images`) immediately without waiting for the next isolate tick.
    pub fn route_load_requests(&self, runtime: &mut verve::Runtime) -> bool {
        let pending = {
            let state = self.state.borrow();
            state.load.active && state.requests.iter().any(is_load_request)
        };
        pending && self.route_requests(runtime)
    }

    /// The images, fonts, worker scripts, dynamic module imports, and preloads the page asked for
    /// are fetched through the loader.
    pub(super) fn route_requests(&self, runtime: &mut verve::Runtime) -> bool {
        let (wanted, dyn_imports, preloads) = {
            let mut state = self.state.borrow_mut();
            (
                std::mem::take(&mut state.load.wanted),
                std::mem::take(&mut state.load.dyn_imports),
                std::mem::take(&mut state.load.module_preloads),
            )
        };
        let mut did = !wanted.is_empty() || !dyn_imports.is_empty() || !preloads.is_empty();
        #[cfg(feature = "web-worker")]
        {
            let scripts = std::mem::take(&mut self.state.borrow_mut().load.workers);
            did |= !scripts.is_empty();
            for (url, kind, script) in scripts {
                let requested = url.clone();
                net::start(
                    runtime.context(),
                    url,
                    Destination::Script,
                    Wait::Worker(requested, kind, script),
                );
            }
        }
        for (url, id) in dyn_imports {
            modules::begin_dynamic(runtime.context(), url, id);
        }
        for (node, url) in preloads {
            modules::preload(runtime.context(), node, url);
        }
        for (url, wait) in wanted {
            net::start(runtime.context(), url, Destination::Style, wait);
        }
        let asked: Vec<Request> = self
            .state
            .borrow_mut()
            .requests
            .extract_if(is_load_request)
            .map(|(request, _)| request)
            .collect();
        did |= !asked.is_empty();
        for request in asked {
            let base = self.state.borrow().base_url();
            match request {
                Request::Image(url) => match Url::parse(&url) {
                    Ok(parsed) => {
                        let (cors, client) = self.image_cors(&url);
                        crate::img_trace::net_img_start(&url);
                        net::start_as(
                            runtime.context(),
                            (parsed, Destination::Image),
                            Vec::new(),
                            (cors, client),
                            Wait::Image(url),
                        );
                    }
                    Err(_) => self.fail_image(runtime, &url),
                },
                // A font is always fetched `cors`, as the CSS Fonts standard says.
                Request::LoadFont { face, url } => match base.join(&url) {
                    Ok(parsed) => net::start_as(
                        runtime.context(),
                        (parsed, Destination::Font),
                        Vec::new(),
                        (CorsMode::Cors { credentials: false }, None),
                        Wait::Font(face),
                    ),
                    Err(_) => self.settle_font(runtime, face, FontOutcome::Failed),
                },
                _ => {}
            }
        }
        did
    }

    /// How the image at `url` is fetched: `cors` when an `<img>` naming it has `crossorigin`,
    /// and then its pixels do not taint a canvas once the server allows it.
    fn image_cors(&self, url: &str) -> (CorsMode, Option<crate::dom::NodeId>) {
        let mut state = self.state.borrow_mut();
        let mut client = None;
        let asking = state.images.nodes.iter().find_map(|(node, img)| {
            if img.url.as_deref() != Some(url) {
                return None;
            }
            // 同一地址仍优先采用带 crossorigin 的请求，普通图片也保留其发起文档。
            client.get_or_insert(*node);
            let attribute = state.dom.get_attr(*node, "crossorigin")?;
            Some((*node, CorsMode::of_attribute(Some(&attribute))))
        });
        match asking {
            Some((node, cors)) => {
                state.images.cors.insert(url.to_owned());
                (cors, Some(node))
            }
            None => (CorsMode::NoCors, client),
        }
    }
}

/// Whether `request` is one the loader answers (a picture or a font), which the next pump asks
/// for.
pub(crate) fn is_load_request(request: &Request) -> bool {
    matches!(request, Request::Image(_) | Request::LoadFont { .. })
}

/// What a worker's script fetch comes to: the text and final URL, when the answer is a success
/// (a status of 200 to 299) and, for `SameOrigin` fetches, its final address after any redirect
/// has the requested URL's origin; else why not. `Classic` (`importScripts()`) is fetched `no-cors`
/// and allows cross-origin addresses and redirects.
#[cfg(feature = "web-worker")]
pub(super) fn worker_script(
    state: &crate::Shared,
    requested: &Url,
    kind: verve::WorkerScriptKind,
    result: super::LoadResult,
) -> Result<verve::FetchedWorkerScript, String> {
    let bytes = result.body.map_err(|error| error.description)?;
    if !(200..300).contains(&result.status) {
        return Err(format!("HTTP status {}", result.status));
    }
    if kind == verve::WorkerScriptKind::SameOrigin {
        let state = state.borrow();
        if !state.schemes.same_origin(&result.url, requested) {
            return Err(format!(
                "the script was redirected to {}, which is of another origin",
                result.url
            ));
        }
    }
    Ok(verve::FetchedWorkerScript {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        url: Some(result.url),
    })
}
