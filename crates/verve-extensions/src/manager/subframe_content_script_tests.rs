use super::*;
use crate::host::InMemoryExtensionHost;
use std::collections::BTreeMap;

#[test]
fn content_scripts_for_frame_withholds_non_all_frames_from_subframes() {
    let mgr = ExtensionManager::new(
        Arc::new(InMemoryExtensionHost::default()),
        None,
        ResourceQuota::default(),
        None,
    );
    let files = BTreeMap::from([
        (
            "manifest.json".into(),
            br#"{
                "manifest_version": 3,
                "name": "Frame Filter Test",
                "version": "1.0.0",
                "content_scripts": [
                    {
                        "matches": ["https://embed.test/*"],
                        "js": ["top_only.js"]
                    },
                    {
                        "matches": ["https://embed.test/*"],
                        "js": ["all_frames.js"],
                        "all_frames": true
                    }
                ]
            }"#
            .to_vec(),
        ),
        ("top_only.js".into(), b"window.__top = 1;".to_vec()),
        ("all_frames.js".into(), b"window.__all = 1;".to_vec()),
    ]);
    mgr.install_in_memory(None, files).expect("install");

    let url = Url::parse("https://embed.test/widget").expect("url");
    let top = mgr.content_scripts_for_frame(&url, false);
    assert_eq!(top.len(), 2);

    let sub = mgr.content_scripts_for_frame(&url, true);
    assert_eq!(sub.len(), 1);
    assert_eq!(sub[0].0.js.len(), 1);
    assert_eq!(sub[0].0.js[0].0, "all_frames.js");
}
