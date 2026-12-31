use std::sync::OnceLock;

use super::*;
use crate::ElectronOptions;
use crate::api::match_pattern::Patterns;
use crate::hub::{Privileges, Proxy, ProxyConfig};

fn host() -> Arc<Hub> {
    Hub::new(ElectronOptions {
        app_path: std::env::current_dir().unwrap(),
        dark: true,
    })
}

fn wire<T: Serialize + serde::de::DeserializeOwned>(value: T) -> T {
    postcard::from_bytes(&postcard::to_allocvec(&value).unwrap()).unwrap()
}

fn page(host: &Arc<Hub>, prefs: &WebPreferences) -> Arc<Hub> {
    let worker = wire(Start::capture(host, prefs).unwrap()).open().unwrap();
    let replies = Arc::new(OnceLock::<mpsc::SyncSender<Answer>>::new());
    let send = Arc::clone(&replies);
    let host = Arc::clone(host);
    let config = prefs.clone();
    let tx = connect(&worker, prefs, move |query| {
        let reply = answer(&host, &config, wire(query))?;
        send.get()
            .expect("connect must not query")
            .try_send(wire(reply))
            .unwrap();
        Ok(())
    });
    assert!(replies.set(tx).is_ok());
    worker
}

#[test]
fn start_keeps_partition_id_and_frame_preloads_but_not_app_arguments() {
    let host = host();
    let mut launch = launcher::Start::development(host.options().app_path.clone());
    launch.argv.push("host-only".into());
    host.set_launch(launch);
    host.set_privileged(vec![Privileged {
        scheme: "app".into(),
        privileges: Privileges {
            standard: true,
            ..Default::default()
        },
    }]);
    let prefs = WebPreferences {
        partition: Some("other".into()),
        ..Default::default()
    };
    host.session_for(None);
    let session = host.session_for(prefs.partition.as_deref());
    session.set_preloads(vec!["one.cjs".into()]);
    session
        .register_preload_script(None, "frame".into(), "two.cjs".into())
        .unwrap();
    session
        .register_preload_script(None, "service-worker".into(), "worker.cjs".into())
        .unwrap();
    let worker = page(&host, &prefs);
    assert!(worker.dark() && worker.launch().argv.is_empty());
    assert_eq!(worker.privileged(), host.privileged());
    let remote = worker.session_for(prefs.partition.as_deref());
    assert_eq!(remote.id(), session.id());
    assert_eq!(remote.frame_preload_paths(), session.frame_preload_paths());
    assert_eq!(remote.frame_preload_paths().len(), 2);
}

#[test]
fn policy_changes_apply_after_startup() {
    let host = host();
    let worker = page(&host, &WebPreferences::default());
    let session = host.session_for(None);
    let remote = worker.session_for(None);
    let url = Url::parse("https://example.test/").unwrap();
    let stage = WebRequestStage::BeforeRequest;
    assert!(!remote.has_permission_handler(false));
    assert_eq!(remote.route(&url), Route::Direct);
    session.set_handled("app", true);
    session.set_permission_handler(false, true);
    session.set_web_request(stage, Some(Patterns::everything()));
    session.set_user_agent(Some("custom".into()));
    let config = ProxyConfig {
        mode: None,
        rules: Some("proxy.test:8080"),
        bypass: None,
    };
    session.set_proxy(Proxy::from_config(&config, || unreachable!()).unwrap());
    assert!(remote.handles("app"));
    assert!(remote.has_permission_handler(false));
    assert!(!remote.has_permission_handler(true));
    assert!(remote.web_request_wants(stage, &url, "xhr"));
    assert_eq!(remote.user_agent().as_deref(), Some("custom"));
    assert_eq!(
        remote.route(&url),
        Route::Via {
            host: "proxy.test".into(),
            port: 8080
        }
    );
    session.set_handled("app", false);
    session.set_web_request(stage, None);
    assert!(!remote.handles("app"));
    assert!(!remote.web_request_wants(stage, &url, "xhr"));
}

#[test]
fn cookies_share_one_host_jar_only_within_the_partition() {
    let host = host();
    let prefs = WebPreferences::default();
    let first = page(&host, &prefs);
    let second = page(&host, &prefs);
    let jar = first.cookies_of(&first.session_for(None));
    let reader = second.cookies_of(&second.session_for(None));
    let url = Url::parse("https://example.test/").unwrap();
    let script = Access {
        scripted: true,
        cross_site: false,
    };
    assert!(jar.store(&url, "a=1", Source::Script, false).is_empty());
    assert_eq!(reader.header(&url, script), "a=1");
    host.cookies_of(&host.session_for(None)).watch();
    assert_eq!(
        jar.store(&url, "b=2; HttpOnly", Source::Http, false).len(),
        1
    );
    assert_eq!(reader.header(&url, script), "a=1");
    assert_eq!(reader.header(&url, Access::default()), "a=1; b=2");
    let other = page(
        &host,
        &WebPreferences {
            partition: Some("other".into()),
            ..prefs
        },
    );
    assert!(
        other
            .cookies_of(&other.session_for(Some("other")))
            .header(&url, script)
            .is_empty()
    );
}

#[test]
#[should_panic(expected = "renderer session unavailable")]
fn lost_session_does_not_bypass_permission_checks() {
    let prefs = WebPreferences::default();
    let worker = Start::capture(&host(), &prefs).unwrap().open().unwrap();
    drop(connect(&worker, &prefs, |_| Ok(())));
    worker.session_for(None).has_permission_handler(false);
}

#[test]
fn sandbox_paths_split_readonly_app_assets_from_writable_cache_and_userdata() {
    let host = host();
    let base = host.options().app_path.clone();
    let mut launch = launcher::Start::development(base.clone());
    launch.resources_path = base.join("resources");
    host.set_launch(launch);
    host.set_user_data(base.join("user-data"));
    let _ = host.code_cache.set(Some(base.join("code-cache")));
    let session = host.session_for(None);
    session.set_preloads(vec![base.join("preloads").join("init.cjs")]);

    let start = Start::capture(&host, &WebPreferences::default()).unwrap();
    let (ro, rw) = start.sandbox_paths();
    assert!(ro.contains(&base));
    assert!(ro.contains(&base.join("resources")));
    assert!(ro.contains(&base.join("preloads")));
    assert_eq!(rw, vec![base.join("code-cache"), base.join("user-data")]);
}
