//! 页面、Worker、HTTP 共用宿主指定的 UA 和语言。未指定时保留 Electron 兼容环境。

use boa_engine::heap::HeapObj;
use boa_engine::object::IntegrityLevel;
use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, js_string};

use crate::native::{self, array, exports, js_text, object};

mod identity;
mod platform;

pub(crate) use identity::Identity;
use identity::{Agent, Languages, Product, machine};
pub use identity::{default_languages, set_default_languages};

/// The Electron release reported by process.versions.electron.
pub const ELECTRON_VERSION: &str = "39.2.0";
/// The Chromium compatibility version shared with process.versions.chrome.
pub const CHROME_VERSION: &str = "142.0.7444.59";

/// 由宿主按正在执行的文档判断，不能信任脚本可覆盖的 isSecureContext。
struct SecureContextCheck(fn(&Context) -> bool);

pub(crate) fn is_secure_context(cx: &Context) -> bool {
    match cx.get_data::<SecureContextCheck>() {
        Some(SecureContextCheck(check)) => check(cx),
        None => !crate::browser_net::web_page(cx),
    }
}

/// The Electron renderer's user agent, including an optional application name and version.
pub fn electron_user_agent(app: Option<(&str, &str)>) -> String {
    let app = app.map_or(String::new(), |(name, version)| {
        format!("{name}/{version} ")
    });
    format!(
        "Mozilla/5.0 ({}) AppleWebKit/537.36 (KHTML, like Gecko) {app}Chrome/{CHROME_VERSION} Electron/{ELECTRON_VERSION} Safari/537.36",
        machine().0
    )
}

/// 浏览器进程自行发出的请求（例如下载）使用的身份头，与 [`crate::Runtime::set_browser_identity`]
/// 设置后网页请求的默认值一致。
pub fn browser_identity_headers(version: &'static str) -> [(&'static str, String); 2] {
    let identity = Identity {
        agent: Some(Agent::browser(version)),
        language: None,
    };
    [
        ("User-Agent", identity.agent().value.clone()),
        ("Accept-Language", identity.accept_language()),
    ]
}

impl crate::Runtime {
    /// 安装按当前执行环境判断的安全上下文检查。页面导航后仍会重新判断。
    pub fn set_secure_context_check(&mut self, check: fn(&Context) -> bool) {
        self.context().insert_data(SecureContextCheck(check));
    }

    /// 选择 Verve 浏览器身份。版本由浏览器包提供，不能使用 JS 运行时的包版本。
    pub fn set_browser_identity(&mut self, version: &'static str) {
        use_agent(self.context(), Agent::browser(version));
    }

    /// 设置网页和其 Worker 使用的首选语言。仅接受一个语言标签，避免注入 HTTP 字段。
    pub fn set_navigator_language(&mut self, language: &str) {
        self.use_languages(Languages::new(language, false));
    }

    /// 页面配置包含首选语言，并按基础语言和英语回退。直接设置语言时不添加回退。
    pub fn set_page_language(&mut self, language: &str) {
        self.use_languages(Languages::new(&language.replace('_', "-"), true));
    }

    fn use_languages(&mut self, languages: Option<Languages>) {
        let Some(languages) = languages else { return };
        let cx = self.context();
        crate::shared(cx).navigator.borrow_mut().language = Some(languages.into());
        if let Some(navigator) = existing(cx) {
            let _ = set_languages(&navigator, cx);
        }
    }
}

pub(crate) fn set_user_agent(cx: &mut Context, agent: String) {
    use_agent(cx, Agent::new(agent, Product::Custom));
}

fn existing(cx: &Context) -> Option<JsObject> {
    native::lazy_value(cx, "navigator")?.as_object()
}

fn use_agent(cx: &mut Context, agent: Agent) {
    crate::shared(cx).navigator.borrow_mut().agent = Some(agent);
    // 已经读取过的 navigator 原地更新。脚本冻结它时，网络仍使用宿主的记录。
    if let Some(navigator) = existing(cx) {
        let _ = set_agent(&navigator, cx);
    }
}

fn set_agent(navigator: &JsObject, cx: &mut Context) -> JsResult<()> {
    let (value, product) = {
        let shared = crate::shared(cx);
        let identity = shared.navigator.borrow();
        let agent = identity.agent();
        (agent.value.clone(), agent.product.clone())
    };
    navigator.set(js_string!("userAgent"), js_text(&value), false, cx)?;
    navigator.set(
        js_string!("appVersion"),
        js_text(value.trim_start_matches("Mozilla/")),
        false,
        cx,
    )?;
    // 仅向 JS 传递宿主自定义的产品版本，不给自定义 UA 增加网络请求头。
    let product = if matches!(product, Product::Custom) {
        Product::from_override(&value)
    } else {
        product
    };
    let vendor = match product {
        Product::Electron => "Google Inc.",
        Product::Browser(_) | Product::Declared { .. } => "Verve",
        Product::Custom => "",
    };
    navigator.set(js_string!("vendor"), js_text(vendor), false, cx)?;
    let data = client_hints(product, cx)?;
    let getter = native::closure(
        cx,
        "get userAgentData",
        0,
        |_, _, data, cx| {
            Ok(if is_secure_context(cx) {
                data.to_js_object().into()
            } else {
                JsValue::undefined()
            })
        },
        HeapObj::from(data),
    );
    navigator.define_property_or_throw(
        js_string!("userAgentData"),
        PropertyDescriptor::builder()
            .get(getter)
            .enumerable(true)
            .configurable(true),
        cx,
    )?;
    Ok(())
}

fn set_languages(navigator: &JsObject, cx: &mut Context) -> JsResult<()> {
    let languages = crate::shared(cx).navigator.borrow().languages();
    let languages: Vec<_> = languages.values.iter().map(|v| js_text(v)).collect();
    navigator.set(js_string!("language"), languages[0].clone(), false, cx)?;
    let languages = array(cx, languages);
    navigator.set(js_string!("languages"), languages, false, cx)?;
    Ok(())
}

fn brands(product: &Product, full: bool, cx: &mut Context) -> JsResult<JsValue> {
    let mut entries = Vec::new();
    for (brand, version) in product.brands(full) {
        let entry = object(cx);
        entry.set(js_string!("brand"), js_text(brand), false, cx)?;
        entry.set(js_string!("version"), js_text(version), false, cx)?;
        entry.set_integrity_level(IntegrityLevel::Frozen, cx)?;
        entries.push(entry.into());
    }
    let list = array(cx, entries);
    if let Some(list) = list.as_object() {
        list.set_integrity_level(IntegrityLevel::Frozen, cx)?;
    }
    Ok(list)
}

#[derive(boa_heap::Trace, boa_engine::JsData)]
struct ClientHints {
    #[boa_heap(ignore)]
    product: Product,
    brands: HeapObj,
}

fn low_entropy(this: &JsValue, cx: &mut Context) -> JsResult<(JsObject, Product)> {
    let data = this
        .as_object()
        .ok_or_else(|| native::type_error("Expected NavigatorUAData"))?;
    let (brands, product) = {
        let hints = data
            .downcast_ref::<ClientHints>()
            .ok_or_else(|| native::type_error("Expected NavigatorUAData"))?;
        (hints.brands.to_js_object(), hints.product.clone())
    };
    let values = object(cx);
    values.set(js_string!("brands"), brands, false, cx)?;
    values.set(js_string!("mobile"), false, false, cx)?;
    values.set(js_string!("platform"), js_text(machine().2), false, cx)?;
    Ok((values, product))
}

fn high_entropy(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let hints = native::iterate_sequence(&native::arg(args, 0), cx)?;
    let (values, product) = low_entropy(this, cx)?;
    // 旧文档持有的引用、没有提示资料的自定义 UA 都不能探测实际平台版本。
    let Some(chromium) = product.chromium() else {
        return Ok(values.into());
    };
    if !is_secure_context(cx) {
        return Ok(values.into());
    }
    // 未请求的高熵字段不能返回，尤其不能为了常规导航去查询系统版本。
    for hint in hints {
        let key = native::text_of(&hint, cx)?;
        let value = match key.as_str() {
            "fullVersionList" => brands(&product, true, cx)?,
            "uaFullVersion" => js_text(chromium),
            _ if matches!(product, Product::Declared { .. }) => continue,
            "architecture" => js_text(match std::env::consts::ARCH {
                "aarch64" | "arm" => "arm",
                "x86_64" | "x86" => "x86",
                other => other,
            }),
            "bitness" => js_text(&usize::BITS.to_string()),
            "platformVersion" => js_text(platform::version()),
            "model" => js_text(""),
            _ => continue,
        };
        values.set(JsString::from(key.as_str()), value, false, cx)?;
    }
    Ok(values.into())
}

fn client_hints(product: Product, cx: &mut Context) -> JsResult<JsObject> {
    let brands = brands(&product, false, cx)?;
    let prototype = cx.intrinsics().constructors().object().prototype();
    let data = native::native_object(
        cx,
        prototype,
        ClientHints {
            product,
            brands: HeapObj::from(brands.as_object().expect("brands is an array")),
        },
    );
    for (key, value) in [
        ("brands", brands),
        ("mobile", false.into()),
        ("platform", js_text(machine().2)),
    ] {
        data.define_property_or_throw(
            JsString::from(key),
            PropertyDescriptor::builder().value(value).enumerable(true),
            cx,
        )?;
    }
    exports(
        cx,
        &data,
        &[
            ("getHighEntropyValues", 1, |this, args, cx| {
                let result = high_entropy(this, args, cx);
                native::settled(result, cx)
            }),
            ("toJSON", 0, |this, _, cx| {
                Ok(low_entropy(this, cx)?.0.into())
            }),
        ],
    )?;
    Ok(data)
}

fn make(context: &mut Context) -> JsResult<JsValue> {
    let navigator = object(context);
    set_agent(&navigator, context)?;
    set_languages(&navigator, context)?;
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let values: [(&str, JsValue); 14] = [
        ("appName", js_text("Netscape")),
        ("appCodeName", js_text("Mozilla")),
        ("product", js_text("Gecko")),
        ("productSub", js_text("20030107")),
        ("vendorSub", js_text("")),
        ("platform", js_text(machine().1)),
        ("hardwareConcurrency", cores.into()),
        ("deviceMemory", 8.into()),
        ("maxTouchPoints", 0.into()),
        ("onLine", true.into()),
        ("cookieEnabled", true.into()),
        ("pdfViewerEnabled", true.into()),
        ("webdriver", false.into()),
        ("doNotTrack", JsValue::null()),
    ];
    for (key, value) in values {
        navigator.set(JsString::from(key), value, false, context)?;
    }
    exports(
        context,
        &navigator,
        &[
            ("javaEnabled", 0, |_, _, _| Ok(false.into())),
            ("vibrate", 1, |_, _, _| Ok(false.into())),
            ("sendBeacon", 2, |_, _, _| Ok(false.into())),
        ],
    )?;
    Ok(navigator.into())
}

pub(crate) fn install(context: &mut Context) -> JsResult<()> {
    native::lazy_global(context, "navigator", make)
}
