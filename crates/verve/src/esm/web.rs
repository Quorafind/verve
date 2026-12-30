use super::{
    Context, JsResult, Loader, ModuleRules, Path, Web, coded_type_error, in_world, module_error,
};

impl Loader {
    /// 尝试按当前世界的导入映射和 Web 规则解析模块地址。网页只查询 URL 时
    /// 仍检查本地文件权限，实际导入再检查宿主源码。交给运行时继续解析的
    /// 标识符通过 `Web::Left` 返回。
    pub(super) fn web_resolve(
        &self,
        specifier: &str,
        parent: Option<&Path>,
        require_source: bool,
        context: &mut Context,
    ) -> JsResult<Web> {
        // The document's map is the main world's: another world's imports (a preload's) are not
        // the page's to redirect, and Node's loader never reads it.
        let map = if crate::world::current_world(context) == crate::MAIN_WORLD {
            self.import_map.borrow().clone()
        } else {
            None
        };
        let hooked = self.source_hook.borrow().clone();
        let web = self.web();
        let resolve_only = web && !require_source;
        // A world with Node loads local modules as its page's preload does, trusted.
        let refused = self.local_refused.get()
            && (!cfg!(feature = "node") || self.rules.get() != ModuleRules::Node);
        if map.is_none() && hooked.is_none() && !web && !refused {
            return Ok(Web::Left(specifier.to_owned()));
        }
        let referrer = self.parent(parent, true, context)?;
        let mut specifier = specifier.to_owned();
        if let Some(map) = map {
            match map.resolve(&specifier, &referrer) {
                Ok(Some(url)) => specifier = url.to_string(),
                Ok(None) => {}
                Err(message) if resolve_only => return Err(coded_type_error(context, &message)),
                Err(message) => {
                    return Err(module_error(context, &message, "ERR_MODULE_NOT_FOUND"));
                }
            }
        }
        // An address the specifier is (a path against the importer, or a whole one), if it is.
        let found = crate::url_like(&specifier, &referrer);
        // A page that is not a local one may not read a local file, whoever imports it:
        // Electron's default rule, Chromium's error and all.
        if let Some(url) = found
            .as_ref()
            .filter(|url| url.scheme() == "file" && refused)
        {
            return Err(coded_type_error(
                context,
                &format!("Failed to fetch dynamically imported module: {url}"),
            ));
        }
        // 网页 import.meta.resolve() 只计算映射后的 URL。源码钩子可能发起
        // 网络请求，只有实际导入模块时才能检查源码和缓存。
        if resolve_only && let Some(url) = found {
            return Ok(Web::Url(url));
        }
        let target = found.clone().filter(|url| self.is_hosted(url));
        if web && target.is_none() {
            return self.web_target(&specifier, found, context);
        }
        match (target, hooked) {
            (Some(url), _)
                if self
                    .modules
                    .borrow()
                    .contains_key(&in_world(context, url.as_str())) =>
            {
                Ok(Web::Url(url))
            }
            (Some(url), Some(hook)) if hook(&url).is_some() => Ok(Web::Url(url)),
            (Some(url), _) if web => Err(coded_type_error(
                context,
                &format!("Failed to fetch dynamically imported module: {url}"),
            )),
            (Some(url), _) => Err(module_error(
                context,
                &format!("Cannot find module '{url}'"),
                "ERR_MODULE_NOT_FOUND",
            )),
            // A bare name under a host's address has no Node to find it.
            (None, _) if found.is_none() && self.is_hosted(&referrer) => Err(module_error(
                context,
                &format!("Failed to resolve module specifier '{specifier}'"),
                "ERR_MODULE_NOT_FOUND",
            )),
            _ => Ok(Web::Left(specifier)),
        }
    }
}
