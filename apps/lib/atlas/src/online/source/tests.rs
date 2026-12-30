use super::*;
fn fixture(url: &str, _: usize) -> std::io::Result<http::Response> {
    let body = if url == BASE {
        br#"{"tiles":["https://tiles.openfreemap.org/planet/20261227_test/{z}/{x}/{y}.pbf"],"minzoom":0,"maxzoom":14}"#.to_vec()
    } else {
        assert_eq!(
            url,
            "https://tiles.openfreemap.org/planet/20261227_test/14/8415/5384.pbf"
        );
        b"\x1a\x18\x0a\x05water\x12\x0d\x18\x03\x22\x09\x09\x00\x00\x12\x10\x00\x00\x10\x0f\x28\x10"
            .to_vec()
    };
    Ok(http::Response {
        status: 200,
        headers: vec![("Cache-Control".into(), "public, max-age=3600".into())],
        body,
    })
}

#[test]
fn reject_other_hosts_and_non_cacheable_responses() {
    assert_eq!(
        revision(&fixture(BASE, 1).unwrap().body).as_deref(),
        Some("20261227_test")
    );
    assert!(revision(
        br#"{"tiles":["https://example.org/planet/x/{z}/{x}/{y}.pbf"],"minzoom":0,"maxzoom":14}"#
    )
    .is_none());
    let mut r = fixture(BASE, 1).unwrap();
    r.headers.push(("cache-control".into(), "no-store".into()));
    assert!(expiry(&r).is_none());
}

#[test]
fn offline_reopen_uses_saved_geometry_without_requesting_metadata() {
    let dir = std::env::temp_dir().join(format!("atlas-saved-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let open = || Source {
        memory: Memory::default(),
        downloads: None,
        fetch: fixture,
        store: Store::open(dir.clone()),
        revision: None,
        retry: Instant::now(),
        used: 0,
        issue: None,
    };
    let tile = Tile(14, 8415, 5384);
    let dam = super::super::DAM;
    open().load(dam, &[tile], true, || true).unwrap();
    let mut offline = open();
    offline.fetch = |_, _| panic!();
    assert!(offline.load(dam, &[tile], false, || true).is_some());
    assert!(offline
        .load(dam, &[Tile(14, 8415, 5385)], false, || true)
        .is_none());
    std::fs::remove_dir_all(dir).unwrap();
}
