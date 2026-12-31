//! 宿主自行发出的请求，例如下载。与网页共用连接池、代理设置和 Profile 的 Cookie。

use url::Url;

use crate::cookies::BrowserCookies;

pub(crate) type Headers = Vec<(String, String)>;

/// 响应的一步进展，依次为响应头、数据块和唯一的终态。
#[cfg_attr(not(feature = "net-service"), allow(dead_code))]
pub(crate) enum Event {
    Head(u16, Headers),
    Chunk(Vec<u8>),
    End,
    /// Node 风格的错误码。
    Fail(String),
}

#[cfg(feature = "net-service")]
mod service {
    use std::sync::Arc;

    use verve::browser_net::CookieJar;
    use verve::transport::preconnect_route;
    use verve_net::{CacheMode, NetService, Request, RequestClass, Sink};

    use super::{BrowserCookies, Event, Headers, Url};
    use crate::net::{next_host_request, route_of, shared_service};

    /// 释放时取消请求。取消返回后不会再有事件。
    pub(crate) struct Fetch {
        service: Arc<NetService>,
        id: u64,
    }

    struct Line<F: FnMut(u64, Event) + Send> {
        id: u64,
        url: Url,
        cookies: BrowserCookies,
        send: F,
        ended: bool,
    }

    impl<F: FnMut(u64, Event) + Send> Line<F> {
        fn end(&mut self, event: Event) {
            self.ended = true;
            (self.send)(self.id, event);
        }
    }

    impl<F: FnMut(u64, Event) + Send> Sink for Line<F> {
        fn head(&mut self, status: u16, _: String, mut headers: Headers) {
            headers.retain(|(name, line)| {
                let cookie = name.eq_ignore_ascii_case("set-cookie");
                if cookie {
                    self.cookies.store(&self.url, line.trim());
                }
                !cookie
            });
            (self.send)(self.id, Event::Head(status, headers));
        }

        fn chunk(&mut self, bytes: Vec<u8>) {
            (self.send)(self.id, Event::Chunk(bytes));
        }

        fn end(mut self: Box<Self>) {
            Line::end(&mut self, Event::End);
        }

        fn fail(mut self: Box<Self>, code: &str, _: String) {
            Line::end(&mut self, Event::Fail(code.to_owned()));
        }
    }

    // 网络线程意外退出时也要给出终态，等待方不能一直阻塞。
    impl<F: FnMut(u64, Event) + Send> Drop for Line<F> {
        fn drop(&mut self) {
            if !self.ended {
                (self.send)(self.id, Event::Fail("ECONNRESET".to_owned()));
            }
        }
    }

    impl Fetch {
        /// 发出一跳 GET 请求。身份头、Cookie 和路由由这里补齐，重定向交给调用方。
        pub(crate) fn start(
            url: &Url,
            mut headers: Headers,
            cookies: &BrowserCookies,
            send: impl FnMut(u64, Event) + Send + 'static,
        ) -> Result<Self, &'static str> {
            let service = shared_service().ok_or("The network service isn't available")?;
            let route = preconnect_route(url, crate::proxy::detect().as_ref())
                .ok_or("The proxy settings aren't valid")?;
            headers.extend(
                verve::browser_identity_headers(env!("CARGO_PKG_VERSION"))
                    .map(|(name, value)| (name.to_owned(), value)),
            );
            let cookie = cookies.header(url);
            if !cookie.is_empty() {
                headers.push(("Cookie".to_owned(), cookie));
            }
            let id = next_host_request();
            let line = Line {
                id,
                url: url.clone(),
                cookies: cookies.clone(),
                send,
                ended: false,
            };
            let request = Request {
                id,
                method: "GET".to_owned(),
                url: url.clone(),
                headers,
                body: None,
                route: route_of(route),
                lenient: true,
                credentials: true,
                // 大文件不进入 HTTP 缓存。
                cache: CacheMode::NoStore,
                partition: cookies.partition().get(),
            };
            service.start_with_class(request, Box::new(line), RequestClass::Other);
            Ok(Self { service, id })
        }

        pub(crate) fn id(&self) -> u64 {
            self.id
        }

        pub(crate) fn pull(&self) {
            self.service.pull(self.id);
        }
    }

    impl Drop for Fetch {
        fn drop(&mut self) {
            self.service.cancel(self.id);
        }
    }
}

#[cfg(feature = "net-service")]
pub(crate) use service::Fetch;

/// 未编译网络服务时没有可用的实例。
#[cfg(not(feature = "net-service"))]
pub(crate) enum Fetch {}

#[cfg(not(feature = "net-service"))]
impl Fetch {
    pub(crate) fn start(
        _: &Url,
        _: Headers,
        _: &BrowserCookies,
        _: impl FnMut(u64, Event) + Send + 'static,
    ) -> Result<Self, &'static str> {
        Err("The network service isn't available")
    }

    pub(crate) fn id(&self) -> u64 {
        match *self {}
    }

    pub(crate) fn pull(&self) {}
}
