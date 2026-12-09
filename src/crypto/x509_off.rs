//! `crypto.X509Certificate` in a build without the `x509` feature: the class is there, as code
//! that probes for it expects, and refuses to read a certificate.

use boa_engine::{Context, JsObject, JsResult, js_string};

use crate::native::{ClassSpec, NewOnly, coded_error};

pub(super) fn install(context: &mut Context, module: &JsObject) -> JsResult<()> {
    let (class, _) = crate::native::class(
        context,
        ClassSpec {
            name: "X509Certificate",
            length: 1,
            init: |_, _, context| {
                Err(coded_error(
                    context,
                    "X509Certificate is not supported by a build without the x509 feature",
                    "ERR_NOT_SUPPORTED",
                ))
            },
            new_only: Some(NewOnly::Class),
            ..Default::default()
        },
    )?;
    module.set(js_string!("X509Certificate"), class, false, context)?;
    Ok(())
}
