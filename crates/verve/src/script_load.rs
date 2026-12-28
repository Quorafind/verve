use std::path::Path;

use boa_engine::{Context, JsResult, Module, Source, script::Script};

use crate::timing;

pub(crate) fn module(source: &str, path: &Path, context: &mut Context) -> JsResult<Module> {
    let timer = timing::compile_begin();
    let module = Module::parse(Source::from_bytes(source).with_path(path), None, context);
    let url = timer.is_some().then(|| path.to_string_lossy().into_owned());
    timing::compile_end(timer, url.as_deref().map(|url| (url, source.len())));
    module
}

/// 无磁盘缓存的宿主直接编译页面脚本，保留源码位置和编译计时。
pub fn classic_script(
    source: &str,
    name: &str,
    _keep: bool,
    context: &mut Context,
) -> JsResult<Script> {
    let timer = timing::compile_begin();
    let script = Script::parse(
        Source::from_bytes(source).with_path(Path::new(name)),
        None,
        context,
    );
    timing::compile_end(timer, None);
    script
}
