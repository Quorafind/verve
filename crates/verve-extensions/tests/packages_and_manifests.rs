#![allow(clippy::unwrap_used)]

use std::fs;

use verve_extensions::{
    ExtensionId, Manifest, ManifestVersion, PackageFormat, build_stored_zip, load_package,
};

#[test]
fn parses_mv2_compatibility_manifest_fields() {
    let mv2 = r#"{
        "manifest_version": 2,
        "name": "Legacy MV2 Ext",
        "version": "1.2.3",
        "permissions": ["storage", "tabs", "https://*.example.com/*", "<all_urls>"],
        "background": {
            "scripts": ["bg1.js", "bg2.js"],
            "persistent": false
        },
        "browser_action": {
            "default_title": "MV2 Button",
            "default_popup": "popup.html"
        },
        "content_security_policy": "script-src 'self' 'unsafe-eval'; object-src 'self'",
        "web_accessible_resources": ["images/*.png"]
    }"#;
    let m = Manifest::parse(mv2).unwrap();
    assert_eq!(m.manifest_version, ManifestVersion::V2);
    assert!(m.permissions.contains("storage"));
    assert!(m.permissions.contains("tabs"));
    assert!(!m.host_permissions.is_empty());
    assert_eq!(
        m.action.as_ref().unwrap().default_title.as_deref(),
        Some("MV2 Button")
    );
    assert_eq!(m.web_accessible_resources.len(), 1);
    assert_eq!(
        m.web_accessible_resources[0].resources,
        vec!["images/*.png"]
    );
}

#[test]
fn loads_zip_crx2_and_crx3_packages_and_rejects_zip_slip() {
    let manifest = br#"{
        "manifest_version": 3,
        "name": "Packed Ext",
        "version": "1.0.0",
        "background": { "service_worker": "sw.js" }
    }"#;
    let zip =
        build_stored_zip(&[("manifest.json", manifest), ("sw.js", b"globalThis.x = 1;")]).unwrap();

    // 1. Plain .zip
    let work = tempfile::tempdir().unwrap();
    let zip_path = work.path().join("ext.zip");
    fs::write(&zip_path, &zip).unwrap();
    let install_dir = work.path().join("installed");
    let loaded = load_package(&zip_path, Some(&install_dir)).unwrap();
    assert_eq!(loaded.format, PackageFormat::Zip);
    assert_eq!(loaded.manifest.name, "Packed Ext");
    assert!(loaded.root.join("sw.js").is_file());

    // 2. CRX2 with deterministic public key ID
    let pubkey = b"fake-der-public-key-for-crx2-test";
    let sig = b"sig";
    let mut crx2 = Vec::new();
    crx2.extend_from_slice(b"Cr24");
    crx2.extend_from_slice(&2u32.to_le_bytes());
    crx2.extend_from_slice(&(pubkey.len() as u32).to_le_bytes());
    crx2.extend_from_slice(&(sig.len() as u32).to_le_bytes());
    crx2.extend_from_slice(pubkey);
    crx2.extend_from_slice(sig);
    crx2.extend_from_slice(&zip);
    let crx2_path = work.path().join("ext.crx");
    fs::write(&crx2_path, &crx2).unwrap();
    let loaded_crx2 = load_package(&crx2_path, Some(&install_dir)).unwrap();
    assert_eq!(loaded_crx2.format, PackageFormat::Crx2);
    assert_eq!(loaded_crx2.id, ExtensionId::from_bytes(pubkey));

    // 3. CRX3 with protobuf SignedData.crx_id (16 raw bytes)
    let raw_id_bytes = [0x01u8; 16];
    let mut signed_data = vec![0x0au8, 16]; // field 1, wire 2, len 16
    signed_data.extend_from_slice(&raw_id_bytes);
    // field 10000 wire 2 -> tag = (10000 << 3) | 2 = 80002 -> varint [0x82, 0xf1, 0x04]
    let mut header = vec![0x82, 0xf1, 0x04, signed_data.len() as u8];
    header.extend_from_slice(&signed_data);
    let mut crx3 = Vec::new();
    crx3.extend_from_slice(b"Cr24");
    crx3.extend_from_slice(&3u32.to_le_bytes());
    crx3.extend_from_slice(&(header.len() as u32).to_le_bytes());
    crx3.extend_from_slice(&header);
    crx3.extend_from_slice(&zip);
    let crx3_path = work.path().join("ext3.crx");
    fs::write(&crx3_path, &crx3).unwrap();
    let loaded_crx3 = load_package(&crx3_path, Some(&install_dir)).unwrap();
    assert_eq!(loaded_crx3.format, PackageFormat::Crx3);
    // 0x01 -> high nibble 0 ('a'), low nibble 1 ('b') repeated 16 times!
    assert_eq!(loaded_crx3.id.as_str(), "abababababababababababababababab");

    // 4. Zip Slip traversal must be rejected!
    let evil_zip =
        build_stored_zip(&[("manifest.json", manifest), ("../escape.txt", b"pwn")]).unwrap();
    let evil_path = work.path().join("evil.zip");
    fs::write(&evil_path, &evil_zip).unwrap();
    let err = load_package(&evil_path, Some(&install_dir)).unwrap_err();
    assert!(err.contains("traversal"), "{err}");
    assert!(!install_dir.join("escape.txt").exists());
}
